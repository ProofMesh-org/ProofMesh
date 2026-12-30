"""Production invariants, with a disposable filesystem and no deployment access."""
import hashlib
import io
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
from pathlib import Path

import pytest
import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "deploy/production"))
import plan
if sys.platform != "win32":
    import fcntl
    import receive
    REAL_TRUSTED_OAUTH_ORIGIN = receive.trusted_oauth_origin
    REAL_CHECK_MCP = receive.check_mcp
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[1]
linux = pytest.mark.skipif(sys.platform == "win32", reason="Linux forced SSH command")
FIXTURE_PRODUCTION_ORIGIN = "https://production.example.invalid"


def unpack_host_receipt(_stream, stage):
    (stage / "release.json").write_text(json.dumps({
        "engine": stage.name, "production_origin": FIXTURE_PRODUCTION_ORIGIN,
    }))


@pytest.fixture(autouse=True)
def receiver_public_origin(monkeypatch):
    if sys.platform != "win32":
        monkeypatch.setattr(receive, "PUBLIC", FIXTURE_PRODUCTION_ORIGIN)
        monkeypatch.setattr(receive, "trusted_oauth_origin", lambda: FIXTURE_PRODUCTION_ORIGIN)


@linux
def test_staging_worker_self_check_runs_as_service_user(tmp_path):
    script = (ROOT / "deploy/proofmesh-host-deploy.sh").read_text()
    check = script[script.index("worker_ver="):script.index("# 2. Run")]
    stage = tmp_path / "fixture stage"
    worker_bin = stage / "worker" / "pm-worker"
    worker_bin.parent.mkdir(parents=True)
    _write_deploy_stub(
        worker_bin,
        "#!/bin/sh\nprintf '%s\\n' \"${role:-receiver}\" \"$0\" \"$@\"\nexit \"$status\"\n",
    )
    # Exercise the actual shell assignment without requiring root or an installed Worker.
    harness = f"""
        set -euo pipefail
        exec 9>/dev/null
        SERVICE_USER=proofmesh
        stage={stage.as_posix()!r}
        runuser() {{
            [[ $1 == -u && $3 == -- && ! -e /dev/fd/9 ]] || return 2
            local role=$2
            shift 3
            role="$role" status="$status" "$@"
        }}
        status=$1
    """ + check
    result = subprocess.run(["bash", "-c", harness, "check", "0"], capture_output=True, text=True, check=True)
    assert result.stdout.splitlines() == [
        "    pm-worker version=proofmesh", worker_bin.as_posix(), "--version",
    ]
    assert subprocess.run(["bash", "-c", harness, "check", "17"]).returncode == 17


@linux
def test_cluster_gate_retries_only_one_timeout(monkeypatch):
    origin = "https://host.test"
    replies = iter([TimeoutError(), b"{}", TimeoutError(), TimeoutError(), b"invalid"])

    def fetch(url, *, timeout):
        assert timeout == 30
        assert url == origin + "/api/cluster/live?public=1"
        result = next(replies)
        if isinstance(result, TimeoutError):
            raise result
        return result

    monkeypatch.setattr(receive, "fetch", fetch)
    receive.check_cluster(origin)
    with pytest.raises(TimeoutError):
        receive.check_cluster(origin)
    with pytest.raises(json.JSONDecodeError):
        receive.check_cluster(origin)


def test_production_contract():
    pins = plan.plan(ROOT)
    wb = json.loads((ROOT / "tests/cross_repo/workbenches-v1.json").read_text(encoding="utf-8"))
    assert pins["verifier"] == wb["verifier"]["commit"]
    assert pins["image"].endswith((ROOT / "deploy/verifier/release-tag").read_text().strip())
    workflow = yaml.load((ROOT / ".github/workflows/production.yml").read_text(), Loader=yaml.BaseLoader)
    assert workflow["on"]["push"]["branches"] == ["main"]
    assert workflow["permissions"] == {"contents": "read"}
    jobs = workflow["jobs"]
    assert jobs["plan"]["outputs"]["verifier"] == "${{ steps.plan.outputs.verifier }}"
    for pub_job in ("publish-verifier", "publish-host", "publish-channels", "publish-release"):
        assert jobs[pub_job]["environment"] == "production"
        assert "github.event_name == 'push'" in jobs[pub_job]["if"]
    assert "release-gate" in jobs["publish-verifier"]["needs"]
    assert {"release-gate", "publish-verifier"}.issubset(set(jobs["publish-host"]["needs"]))
    assert "publish-host" in jobs["publish-channels"]["needs"]
    assert "publish-channels" in jobs["publish-release"]["needs"]
    assert set(jobs["release-gate"]["needs"]) == {"core", "rust", "integration", "web"}
    assert set(jobs["integration"]["needs"]) == {"plan", "host", "client"}
    assert jobs["plan"]["outputs"]["image_digest"] == "${{ steps.image.outputs.image_digest }}"
    integration = next(s for s in jobs["integration"]["steps"] if "NEW_IMAGE" in s.get("env", {}))
    for env in (integration["env"], jobs["publish-host"]["env"]):
        assert env["NEW_IMAGE"] == "${{ needs.plan.outputs.new_image }}"
        assert env["IMAGE_DIGEST"] == "${{ needs.plan.outputs.image_digest }}"
    assert 'IMAGE="${IMAGE%:*}@$IMAGE_DIGEST"' in integration["run"]


def test_release_pr_runs_one_rust_workflow_only_after_a_valid_plan():
    root = ROOT / ".github/workflows"
    production = yaml.load((root / "production.yml").read_text(), Loader=yaml.BaseLoader)
    rust = yaml.load((root / "ci-rust.yml").read_text(), Loader=yaml.BaseLoader)
    assert production["on"]["pull_request"]["branches"] == ["main"]
    assert "paths" not in production["on"]["pull_request"]
    assert rust["on"]["pull_request"]["branches-ignore"] == ["main"]
    assert "workflow_call" in rust["on"] and "workflow_dispatch" in rust["on"]
    jobs = production["jobs"]
    assert jobs["rust"]["uses"] == "./.github/workflows/ci-rust.yml"
    for name in ("rust", "host"):
        assert jobs[name]["needs"] == "plan"
        assert "if" not in jobs[name]
    steps = jobs["plan"]["steps"]
    version = next(s for s in steps if s.get("name") == "Refuse version reuse or downgrade")
    assert steps.index(version) < next(i for i, s in enumerate(steps) if s.get("id") == "image")

    workspace, native = (rust["jobs"][key] for key in ("rust", "native"))
    for job in (workspace, native):
        assert not {"if", "needs", "continue-on-error"} & job.keys()
        assert job["services"]["postgres"]["image"] == "postgres:16"
        assert job["env"]["PROOFMESH_REQUIRE_PG_TEST"] == "1"
    assert any("cargo test" in s.get("run", "") and "--workspace" in s["run"] for s in workspace["steps"])
    suite, = (s for s in native["steps"] if "run_native_pg_tests.sh" in s.get("run", ""))
    assert suite["env"]["PG_CONTAINER_ID"] == "${{ job.services.postgres.id }}"
    assert any('cargo "+$msrv" check' in s.get("run", "") for s in native["steps"])


@linux
def test_release_version_guard_accepts_only_forward_versions_or_an_exact_retry(tmp_path):
    workflow = yaml.load((ROOT / ".github/workflows/production.yml").read_text(), Loader=yaml.BaseLoader)
    steps = workflow["jobs"]["plan"]["steps"]
    guard = next(s["run"] for s in steps if s.get("name") == "Refuse version reuse or downgrade")

    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid", *args],
            cwd=tmp_path, text=True,
        ).strip()

    git("init", "-q")
    git("commit", "--allow-empty", "-qm", "released")
    released = git("rev-parse", "HEAD")
    git("tag", "v4.9.0")
    git("commit", "--allow-empty", "-qm", "candidate")
    head = git("rev-parse", "HEAD")
    for version, sha, allowed in (
        ("4.8.9", head, False), ("4.9.0", head, False), ("4.9.0", released, True), ("4.10.0", head, True),
    ):
        result = subprocess.run(
            ["bash", "-c", guard], cwd=tmp_path,
            env={**os.environ, "GITHUB_SHA": sha, "VERSION": version}, capture_output=True, text=True,
        )
        assert (result.returncode == 0) == allowed, (version, sha, result.stderr)


@pytest.fixture
def participant_image(tmp_path):
    """A bumps the image, B changes only README. No network or Docker daemon."""
    if not shutil.which("jq"):
        pytest.skip("jq is required on production runners")
    env = {
        "HOME": str(tmp_path), "PATH": os.environ["PATH"], "RUNNER_TEMP": str(tmp_path),
        "GITHUB_OUTPUT": "/dev/stdout", "DIGEST": "sha256:" + "a" * 64,
    }
    registry = "ghcr.io/proofmesh-org/proofmesh-verifier:"
    old, new = "participant-v3.99.1", "participant-v3.99.2"
    env["IMAGE"] = registry + new

    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid", *args],
            cwd=tmp_path, env=env, text=True,
        ).strip()

    def commit(name):
        git("add", ".")
        git("commit", "-qm", name)
        return git("rev-parse", "HEAD")

    git("init", "-q")
    deploy = tmp_path / "deploy"
    (deploy / "production").mkdir(parents=True)
    (deploy / "verifier").mkdir()
    shutil.copy(ROOT / "deploy/production/image.sh", deploy / "production/image.sh")
    (deploy / "production/release.json").write_text(json.dumps({
        "verifier": "b" * 40, "goldbach_baseline": {"commit": "c" * 40},
    }))
    tag = deploy / "verifier/release-tag"
    tag.write_text(old)
    before = commit("released")
    tag.write_text(new)
    a = commit("A")
    (tmp_path / "README").write_text("unrelated")
    b = commit("B")
    env.update(GITHUB_SHA=b, PREVIOUS=before, REVISION=a, IMAGE_DIGEST=env["DIGEST"])

    def run(script, *, published=False, drift=None, own=False, **overrides):
        if drift:
            (deploy / drift).write_text('{"verifier":"different"}')
            env["GITHUB_SHA"] = commit("C")
        if own:
            overrides["REVISION"] = env["GITHUB_SHA"]
        receipt = json.dumps({
            "engine": a if published else before, "image": registry + (new if published else old),
            "digest": env["DIGEST"],
        })
        return subprocess.run(
            ["bash", "-c", r'''
                set -euo pipefail
                curl() {
                  [[ "$*" == *"/releases/latest/download/release.json" ]] || exit 20
                  echo "$RECEIPT"
                  return "${CURL_RC:-0}"
                }
                require_tip() { echo checked > tip-check; }
                docker() {
                  if [[ "$1 $2" == "buildx build" ]]; then
                    echo "$*" >> push-attempt
                    while [[ "$1" != --metadata-file ]]; do shift; done
                    jq -n --arg d "${BUILT_DIGEST:-$DIGEST}" '{"containerimage.digest": $d}' > "$2"
                    return
                  fi
                  [[ "$1 $2 $3" == "buildx imagetools inspect" ]] || exit 21
                  if [[ "$4" == "$IMAGE" ]]; then
                    if [[ -n "${ERROR:-}" && ! -f push-attempt ]]; then echo "$ERROR" >&2; return 1; fi
                    echo "$DIGEST"
                  elif [[ "$4" != "${IMAGE%:*}@$DIGEST" ]]; then
                    exit 22
                  elif [[ "$5" == --raw ]]; then
                    jq -n --arg arch "${ARM:-arm64}" '{manifests: (["amd64",$arch] | map({platform:{os:"linux",architecture:.}}))}'
                  else
                    jq -n --arg x "$REVISION" --arg y "${ARM_REV-$REVISION}" '
                      def config($rev): {config:{Labels:{"org.opencontainers.image.revision":$rev}}};
                      {"linux/amd64": config($x), "linux/arm64": config($y)}'
                  fi
                }
            ''' + script],
            cwd=tmp_path, env=dict(env, RECEIPT=receipt, **overrides), text=True, capture_output=True,
        )

    return run, env


@linux
@pytest.mark.parametrize(("inputs", "decision"), [
    ({"ERROR": "ERROR: manifest unknown: manifest unknown"}, "build"),
    ({"ERROR": "ERROR: ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.99.2: not found"}, "build"),
    ({"published": True}, "reuse"),
    ({}, "reuse"),  # A pushed, but did not finish publishing its receipt.
    ({"published": True, "drift": "production/release.json"}, "stop"),
    ({"published": True, "drift": "verifier/Dockerfile"}, "stop"),
    ({"published": True, "drift": "verifier/participant-entrypoint.sh"}, "stop"),
    ({"published": True, "REVISION": "0" * 40}, "stop"),
    ({"drift": "verifier/Dockerfile"}, "stop"),
    ({"drift": "production/release.json"}, "stop"),
    ({"published": True, "ERROR": "MANIFEST_UNKNOWN"}, "stop"),
    ({"published": True, "DIGEST": "sha256:" + "f" * 64}, "stop"),
    ({"ERROR": "ERROR: lookup ghcr.io: host not found"}, "stop"),
    ({"ERROR": "ERROR: denied: not found"}, "stop"),
    ({"ERROR": "ERROR: context deadline exceeded"}, "stop"),
    ({"CURL_RC": "28"}, "stop"),
    ({"DIGEST": "bad"}, "stop"),
    ({"ARM": "amd64"}, "stop"),
    ({"ARM_REV": "f" * 40}, "stop"),
    ({"ARM_REV": ""}, "stop"),
    ({"REVISION": "0" * 40}, "stop"),
])
def test_production_image_plan(participant_image, inputs, decision):
    run, env = participant_image
    workflow = yaml.load((ROOT / ".github/workflows/production.yml").read_text(), Loader=yaml.BaseLoader)
    step = next(s for s in workflow["jobs"]["plan"]["steps"] if s.get("id") == "image")
    assert step["env"] == {"IMAGE": "${{ steps.plan.outputs.image }}"}
    result = run(step["run"], **inputs)
    if decision == "stop":
        assert result.returncode != 0 and not result.stdout, result
    else:
        assert result.returncode == 0, result.stderr
        assert result.stdout.splitlines() == (
            ["new_image=true"] if decision == "build" else ["new_image=false", "image_digest=" + env["DIGEST"]]
        )


@linux
@pytest.mark.parametrize(("inputs", "built", "ok"), [
    ({"NEW_IMAGE": "false"}, False, True),
    ({"NEW_IMAGE": "false", "IMAGE_DIGEST": "sha256:" + "f" * 64}, False, False),
    ({"NEW_IMAGE": "true", "ERROR": "timeout: not found"}, False, False),
    ({"NEW_IMAGE": "true"}, False, False),  # Tag appeared after planning, from another revision.
    ({"NEW_IMAGE": "true", "own": True}, False, True),
    ({"NEW_IMAGE": "true", "own": True, "ARM_REV": "d" * 40}, False, False),
    ({"NEW_IMAGE": "true", "own": True, "ERROR": "MANIFEST_UNKNOWN"}, True, True),
    ({"NEW_IMAGE": "true", "own": True, "ERROR": "MANIFEST_UNKNOWN", "BUILT_DIGEST": "sha256:" + "e" * 64},
     True, False),
])
def test_production_image_publish_recheck(participant_image, tmp_path, inputs, built, ok):
    run, env = participant_image
    publish = (ROOT / "deploy/production/publish.sh").read_text()
    check = publish[publish.index("source deploy/production/image.sh"):publish.index("jq --arg engine")]
    for rel in ("worker/pm-worker", "candidate/production-worker-arm64/pm-worker", "deploy/verifier/participant-entrypoint.sh"):
        path = tmp_path / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("fixture")
    result = run('work="$RUNNER_TEMP"\nstage="$RUNNER_TEMP"\nprevious="$PREVIOUS"\n' + check, **inputs)
    assert (result.returncode == 0) == ok, result
    push = tmp_path / "push-attempt"
    assert push.exists() == built
    if built:
        assert (tmp_path / "tip-check").exists()
        assert "--platform linux/amd64,linux/arm64" in push.read_text()
        assert f"-t {env['IMAGE']} --push" in push.read_text()


def test_plan_check_bom_rejects_drift(tmp_path):
    for rel in (
        "deploy/production/release.json",
        "deploy/verifier/release-tag",
        "deploy/verifier/compose.yml",
        "tests/cross_repo/workbenches-v1.json",
        ".github/workflows/participant-v3.yml",
        ".github/workflows/participant-image.yml",
        ".github/workflows/workbench-cross-repo.yml",
    ):
        dst = tmp_path / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_bytes((ROOT / rel).read_bytes())

    assert plan.check_bom(tmp_path)["verifier"] == plan.plan(tmp_path)["verifier"]
    # DEV Client pin remains independent of the stable release pin.
    pv3_path = tmp_path / ".github/workflows/participant-v3.yml"
    orig_pv3 = pv3_path.read_text(encoding="utf-8")
    stable_pin = plan.plan(tmp_path)["client"]
    pv3_path.write_text(orig_pv3.replace(stable_pin, "b" * 40), encoding="utf-8")
    with pytest.raises(ValueError, match="stable client ref"):
        plan.check_bom(tmp_path)
    pv3_path.write_text(orig_pv3, encoding="utf-8")
    dev_pin = plan.dev_client_pin(tmp_path)
    pv3_path.write_text(orig_pv3.replace(dev_pin, "a" * 40), encoding="utf-8")
    assert plan.dev_client_pin(tmp_path) == "a" * 40
    assert plan.plan(tmp_path)["client"] == plan.plan(ROOT)["client"]
    pv3_path.write_text(orig_pv3.replace(dev_pin, "dev"), encoding="utf-8")
    with pytest.raises(ValueError, match="pin DEV Client"):
        plan.check_bom(tmp_path)
    pv3_path.write_text(orig_pv3, encoding="utf-8")

    # 1. Verifier commit mismatch between release.json and workbenches-v1.json.
    wb_path = tmp_path / "tests/cross_repo/workbenches-v1.json"
    orig_wb = wb_path.read_text(encoding="utf-8")
    wb = json.loads(orig_wb)
    wb["verifier"]["commit"] = "0" * 40
    wb_path.write_text(json.dumps(wb), encoding="utf-8")
    with pytest.raises(ValueError, match="workbenches-v1.json verifier.commit"):
        plan.check_bom(tmp_path)
    wb_path.write_text(orig_wb, encoding="utf-8")

    # 2. Floating goldbach-proofs refs/heads/main in participant-image.yml.
    pimg_path = tmp_path / ".github/workflows/participant-image.yml"
    orig_pimg = pimg_path.read_text(encoding="utf-8")
    pimg_path.write_text(
        orig_pimg + "\n# git ls-remote https://github.com/ProofMesh-org/goldbach-proofs.git refs/heads/main\n",
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="floating goldbach-proofs"):
        plan.check_bom(tmp_path)
    pimg_path.write_text(orig_pimg, encoding="utf-8")

    # 3. Hardcoded ProofMesh-Verifier 40-hex ref in workbench-cross-repo.yml (fetch or checkout).
    wcr_path = tmp_path / ".github/workflows/workbench-cross-repo.yml"
    orig_wcr = wcr_path.read_text(encoding="utf-8")
    assert 'ProofMesh-Verifier.git "$sha"' in orig_wcr
    wcr_path.write_text(
        orig_wcr.replace(
            'ProofMesh-Verifier.git "$sha"',
            "ProofMesh-Verifier.git " + "3" * 40,
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="resolve ProofMesh-Verifier from workbenches-v1.json"):
        plan.check_bom(tmp_path)
    wcr_path.write_text(
        orig_wcr + "\n# repository: ProofMesh-org/ProofMesh-Verifier\n# comment\n# ref: " + "3" * 40 + "\n",
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="resolve ProofMesh-Verifier from workbenches-v1.json"):
        plan.check_bom(tmp_path)
    wcr_path.write_text(orig_wcr, encoding="utf-8")

    # 4. Invalid goldbach_baseline repo in release.json.
    rel_path = tmp_path / "deploy/production/release.json"
    orig_rel = rel_path.read_text(encoding="utf-8")
    rel = json.loads(orig_rel)
    rel["goldbach_baseline"]["repo"] = "evil-org/goldbach-proofs"
    rel_path.write_text(json.dumps(rel), encoding="utf-8")
    with pytest.raises(ValueError, match="invalid goldbach_baseline pin"):
        plan.check_bom(tmp_path)
    rel_path.write_text(orig_rel, encoding="utf-8")

    # 5. Re-introducing retired :participant-v1 alias in participant-image.yml (DEC-29).
    pimg_path.write_text(
        orig_pimg + '\n          docker buildx imagetools create -t "$IMAGE:participant-v1" "$IMAGE@sha256:0"\n',
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="retired :participant-v1 alias"):
        plan.check_bom(tmp_path)
    pimg_path.write_text(orig_pimg, encoding="utf-8")

    # 6. Orphan SHA prefix in workflow or BOM (PR-W4-04).
    pimg_path.write_text(orig_pimg + "\n# ref: 120c92f0\n", encoding="utf-8")
    with pytest.raises(ValueError, match="orphan commit prefix"):
        plan.check_bom(tmp_path)
    pimg_path.write_text(orig_pimg, encoding="utf-8")


def test_delivery_release_uses_a_separate_kit_and_explicit_smoke():
    def job(file, name):
        config = yaml.load((ROOT / f".github/workflows/{file}.yml").read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        return config["jobs"][name]

    build = job("build-host", "build")
    uploads = [s["with"] for s in build["steps"] if s.get("uses", "").startswith("actions/upload-artifact@")]
    assert {u["name"] for u in uploads} == {"${{ inputs.artifact }}", "${{ inputs.artifact }}-verifier-lanes"}
    host = next(u for u in uploads if u["name"] == "${{ inputs.artifact }}")
    assert host["path"].endswith("/pm-host-release.tar.gz")
    package = next(s["run"] for s in build["steps"] if "verifier-lanes/package.sh" in s.get("run", ""))
    assert 'release-stage/worker/pm-worker' in package and 'independent-verifier/target/' in package
    assert "pm-verifier-server" in package
    assert not (ROOT / ".github/workflows/deploy-production-host.yml").exists()
    publish = job("production", "publish-host")
    host_step = next(s for s in publish["steps"] if "EXPECTED_VERIFY_LANES" in s.get("env", {}))
    assert host_step["env"]["EXPECTED_VERIFY_LANES"] == "${{ vars.PRODUCTION_VERIFY_LANES }}"
    commands = (ROOT / "deploy/production/publish.sh").read_text(encoding="utf-8")
    before, after = commands.split('| remote host "$previous" "$GITHUB_SHA"')
    assert '--validate-only' in before and 'cmp - "$stage/worker/pm-worker"' in before
    assert after.index('check_verifier_lanes.sh') < after.index('client_git push')
    assert '"$kit" "$kit.sha256"' in after


@linux
def test_expected_delivery_workers_do_not_use_free_slots_or_pool_totals(tmp_path, monkeypatch):
    if not shutil.which("jq"):
        pytest.skip("jq is required on the deploy runner")
    script = ROOT / "scripts/check_verifier_lanes.sh"
    for path in [script, *(ROOT / "deploy/verifier-lanes").glob("*.sh")]:
        subprocess.run(["bash", "-n", path], check=True)
    _write_deploy_stub(tmp_path / "curl", '#!/bin/sh\necho called >> "$CALLS"\nprintf "%s" "$RESPONSE"\n')
    _write_deploy_stub(tmp_path / "sleep", "#!/bin/sh\nexit 0\n")
    monkeypatch.setenv("PATH", str(tmp_path) + os.pathsep + os.environ["PATH"])
    calls = tmp_path / "calls"
    monkeypatch.setenv("CALLS", str(calls))

    def check(names, value, *flags):
        monkeypatch.setenv("RESPONSE", json.dumps({
            "online": {"verifiers": {"online_workers": 10, "total_slots": 20, "capacity": value}}
        }))
        return subprocess.run(["bash", script, names, "https://host.invalid", *flags], capture_output=True).returncode

    assert check("", {}) == 0
    for bad in ["L1", "A", "AXIOMS,", "AXIOMS,AXIOMS", "AXIOMS L2", "BUILD_L2\n"]:
        assert check(bad, {}) == 2
    assert check("AXIOMS,BUILD_L2", {}, "--validate-only") == 0
    assert not calls.exists()
    busy = {"reported": True, "workers": 1, "free_slots": 0}
    assert check("BUILD_L1,BUILD_L2", {"BUILD_L1": busy, "BUILD_L2": busy}) == 0
    assert len(calls.read_text().splitlines()) == 1
    for invalid in [None, {}, {**busy, "reported": False}, {**busy, "workers": 0}, {**busy, "workers": "1"}]:
        assert check("L2,AXIOMS", {"L2": busy, "AXIOMS": invalid}) == 1


@linux
def test_verifier_installer_accepts_only_split_role_values(tmp_path):
    installer = (ROOT / "deploy/verifier-lanes/install-node.sh").read_text(encoding="utf-8")
    checks = installer[installer.index("validate_env() {"):installer.index('grep -Fxq "PM_VERIFY_STATE=')]
    queue, worker = tmp_path / "queue", tmp_path / "worker"
    queue.write_text("PM_VERIFY_BIND=127.0.0.1:8794\nPM_VERIFY_CAPABILITY=lean4:l2\n")
    good = "PM_VERIFY_URL=http://127.0.0.1:8794\nPM_VERIFY_TOOLKIT_BIN=/opt/bin/check_guards.py\n"

    def status(extra):
        worker.write_text(good + extra)
        command = 'set -eu\nqueue=$1\nworker=$2\n' + checks
        return subprocess.run(["bash", "-c", command, "check", queue, worker], capture_output=True).returncode

    assert status("") == 0
    for extra in ["PM_VERIFY_RECEIPT_KEY=x", "PM_VERIFY_URL=http://other", "PM_VERIFY_PLANS=/tmp",
                  "OTHER=x", "PM_VERIFY_TOOLKIT_REPO=bad path", "PM_VERIFY_WORKER_ID=x=y"]:
        assert status(extra + "\n") != 0


def test_version_drift_blocks_release(tmp_path):
    for name, data in {
        "pyproject.toml": '[project]\nversion = "3.1.0"',
        "rust/Cargo.toml": '[workspace.package]\nversion = "3.1.0"',
        "rust/crates/pm-domain/src/lib.rs": 'pub const HOST_VERSION: &str = "3.1.0";',
    }.items():
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)
    assert plan.release_version(tmp_path) == "3.1.0"
    path.write_text('pub const HOST_VERSION: &str = "3.0.0";')
    with pytest.raises(ValueError, match="does not advertise"):
        plan.release_version(tmp_path)


@linux
@pytest.mark.parametrize("component", ["assets", "host"])
def test_failed_switch_restores_only_affected_link(tmp_path, monkeypatch, component):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    old = tmp_path / "previous"
    old.mkdir()
    for name in ("host", "assets"):
        (tmp_path / name).symlink_to(old)
    calls = []
    monkeypatch.setattr(subprocess, "run", lambda args, check: calls.append(args))
    monkeypatch.setattr(receive.time, "sleep", lambda _: None)

    def broken(*args):
        raise RuntimeError("unhealthy")

    monkeypatch.setattr(receive, "verify", broken)
    with pytest.raises(RuntimeError, match="unhealthy"):
        receive.activate(component, tmp_path / "new")
    assert (tmp_path / "host").resolve() == (tmp_path / "assets").resolve() == old
    restarts = [cmd for cmd in calls if cmd[1] == "restart"]
    assert len(restarts) == (2 if component == "host" else 0)


@linux
def test_schema_mismatch_stops_before_backup_or_switch(monkeypatch, tmp_path):
    header = json.loads((ROOT / "proofmesh/schema/sql/manifest.json").read_bytes())
    (tmp_path / "manifest.json").write_text(json.dumps({
        "baseline": header["baseline"],
        "migrations": [
            {
                "version": 1,
                "name": "verifier-hot-partial-indexes",
                "sql": "migrations/0001-verifier-hot-partial-indexes.sql",
                "checksum": "6ea1edd503333d8e8599af50e66f702c3c440377dc35ebd5927cc356e2f2c9d1",
            }
        ],
    }))
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "0|base-ddl|\n")
    monkeypatch.setattr(subprocess, "run", lambda *a, **kw: pytest.fail("unexpected side effect"))
    with pytest.raises(RuntimeError, match="schema mismatch"):
        receive.preflight(tmp_path)


@linux
def test_reject_stale_host_and_assets(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    (tmp_path / "host").mkdir()
    (tmp_path / "host/release.json").write_text(json.dumps({"engine": "a"*40}))
    for action in ("host", "assets"):
        with pytest.raises(RuntimeError):
            receive.receive(f"{action} {'b'*40} {'c'*40}", io.BytesIO())


@linux
def test_host_archive_accepts_build_sidecar_only(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    for extra in ("pm-host.sha256", "unexpected"):
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz") as archive:
            for name in ("pm-host", extra):
                item = tarfile.TarInfo("./bin/" + name)
                item.size = len(name)
                archive.addfile(item, io.BytesIO(name.encode()))
        stream.seek(0)
        dest = tmp_path / extra
        dest.mkdir()
        if extra == "unexpected":
            with pytest.raises(ValueError, match="unexpected release entry"):
                receive.unpack(stream, dest)
        else:
            receive.unpack(stream, dest)
            assert os.access(dest / "bin/pm-host", os.X_OK)
            assert not os.access(dest / "bin/pm-host.sha256", os.X_OK)


@linux
def test_unpack_sets_pm_worker_executable_and_keeps_metadata_non_executable(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        for name, data in (
            ("bin/pm-host", b"host-elf"),
            ("bin/pm-host.sha256", b"0" * 64 + b"\n"),
            ("worker/pm-worker", b"worker-elf"),
            ("worker/pm-worker.sha256", b"1" * 64 + b"\n"),
            ("worker/worker-bundle.json", b"{}\n"),
        ):
            item = tarfile.TarInfo("./" + name)
            item.size = len(data)
            item.mode = 0o644
            archive.addfile(item, io.BytesIO(data))
    stream.seek(0)
    receive.unpack(stream, tmp_path)
    assert (tmp_path / "bin/pm-host").stat().st_mode & 0o777 == 0o755
    assert (tmp_path / "worker/pm-worker").stat().st_mode & 0o777 == 0o755
    assert os.access(tmp_path / "worker/pm-worker", os.X_OK)
    assert not os.access(tmp_path / "worker/pm-worker.sha256", os.X_OK)
    assert not os.access(tmp_path / "worker/worker-bundle.json", os.X_OK)


@linux
@pytest.mark.parametrize("name", ["../outside", "/outside", "web/link"])
def test_reject_archive_escape(tmp_path, name, monkeypatch):
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        item = tarfile.TarInfo(name)
        if name == "web/link":
            item.type = tarfile.SYMTYPE
            item.linkname = "/"
        archive.addfile(item)
    stream.seek(0)
    with pytest.raises(ValueError):
        receive.unpack(stream, tmp_path)

@linux
def test_mcp_gate_demands_draft_tools_without_claiming(monkeypatch, tmp_path):
    def run(command, **kwargs):
        assert command[:3] == ["runuser", "-u", "proofmesh-smoke"]
        methods = [json.loads(line)["method"] for line in kwargs["input"].splitlines()]
        assert methods == ["initialize", "tools/list"]
        return subprocess.CompletedProcess(command, 0, '{"id":1,"result":{}}\n{"id":2,"result":{"tools":[]}}')

    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(RuntimeError, match="public MCP"):
        receive.check_mcp(tmp_path)


@linux
def test_low_space_blocks_archive_before_reading(monkeypatch, tmp_path):
    from types import SimpleNamespace

    free = receive.RESERVE_BYTES + receive.MAX_RELEASE_BYTES - 1
    monkeypatch.setattr(receive.shutil, "disk_usage", lambda _: SimpleNamespace(free=free))
    with pytest.raises(RuntimeError, match="insufficient space"):
        receive.unpack(io.BytesIO(), tmp_path)
    assert not list(tmp_path.iterdir())


@linux
@pytest.mark.parametrize("failure", ["space", "dump", "sync", "catalog", None])
def test_only_complete_backups_are_published(tmp_path, monkeypatch, failure):
    from types import SimpleNamespace

    monkeypatch.setattr(receive, "BASE", tmp_path)
    stage = tmp_path / ("a" * 40)
    stage.mkdir()
    (stage / "manifest.json").write_text(json.dumps({
        "baseline": {"version": 0, "name": "base-ddl", "checksum": ""}, "migrations": []
    }))
    results = iter(["0|base-ddl|\n", "1024\n"])
    monkeypatch.setattr(subprocess, "check_output", lambda *args, **kwargs: next(results))
    free = [receive.RESERVE_BYTES + 2048]
    monkeypatch.setattr(receive.shutil, "disk_usage", lambda _: SimpleNamespace(free=free[0]))
    popen = subprocess.Popen

    def dump(args, **kwargs):
        assert args[0] == "pg_dump"
        if failure == "space":
            free[0] = receive.RESERVE_BYTES
        code = "print('fixture')" + ("; raise SystemExit(1)" if failure == "dump" else "")
        return popen([sys.executable, "-c", code], **kwargs)

    def catalog(args, **kwargs):
        assert args[:2] == ["pg_restore", "--list"]
        if failure == "catalog":
            raise subprocess.CalledProcessError(1, args)

    if failure == "sync":
        def fail_sync(fd):
            raise OSError("backup sync failed")
        monkeypatch.setattr(os, "fsync", fail_sync)

    monkeypatch.setattr(subprocess, "Popen", dump)
    monkeypatch.setattr(subprocess, "run", catalog)
    if failure:
        with pytest.raises((RuntimeError, subprocess.CalledProcessError, OSError)):
            receive.preflight(stage)
        assert not list((tmp_path / "backups").iterdir())
    else:
        receive.preflight(stage)
        snapshot, = (tmp_path / "backups").glob("*.dump")
        assert snapshot.stat().st_mode & 0o777 == 0o600
        assert snapshot.read_text() == "fixture\n"


@linux
def test_retention_report_keeps_separate_rollback_targets_and_newest_three(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    releases = tmp_path / "releases"
    backups = tmp_path / "backups"
    releases.mkdir()
    backups.mkdir()
    for index in range(8):
        sha = f"{index:040x}"
        directory = releases / sha
        directory.mkdir()
        os.utime(directory, (index, index))
        (backups / f"{index}-{sha}.dump").touch()
    for index, name in enumerate(("host", "assets", "host-previous", "assets-previous")):
        (tmp_path / name).symlink_to(releases / f"{index:040x}")
    (releases / ("f" * 40)).symlink_to(tmp_path)
    (backups / "manual.dump").touch()
    report = receive.retention_report()
    assert report["review_releases"] == [f"{4:040x}"]
    assert len(report["review_backups"]) == 5
    assert len(list(backups.iterdir())) == 9
    assert len(list(releases.iterdir())) == 9


@linux
def test_preflight_failure_leaves_no_release_or_switched_links(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    old = "a" * 40
    new = "b" * 40
    (tmp_path / "host").mkdir()
    (tmp_path / "host/release.json").write_text(json.dumps({"engine": old}))
    (tmp_path / "releases").mkdir()
    monkeypatch.setattr(receive, "unpack", unpack_host_receipt)
    monkeypatch.setattr(receive, "check_release", lambda *_: None)

    def fail(stage):
        assert stage.name == new
        assert not (tmp_path / "releases" / new).exists()
        raise RuntimeError("backup interrupted")

    with pytest.raises(RuntimeError, match="smoke token"):
        monkeypatch.setattr(receive, "SMOKE_TOKEN", tmp_path / "missing.token")
        receive.receive(f"host {old} {new}", io.BytesIO())
    assert not list((tmp_path / "releases").iterdir())
    monkeypatch.setattr(receive, "check_smoke_identity", lambda: None)
    monkeypatch.setattr(receive, "preflight", fail)
    with pytest.raises(RuntimeError, match="backup interrupted"):
        receive.receive(f"host {old} {new}", io.BytesIO())
    assert not list((tmp_path / "releases").iterdir())
    assert receive.read(tmp_path / "host/release.json")["engine"] == old


@linux
def test_assets_verify_uses_hosted_v3_client_and_root_redirects(tmp_path, monkeypatch):
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    monkeypatch.setattr(receive, "BASE", tmp_path)
    candidate = tmp_path / "candidate"
    client = candidate / "client"
    hosted = candidate / "web/client/v3"
    client.mkdir(parents=True)
    hosted.mkdir(parents=True)
    # Installed before Web build receipts were introduced.
    (candidate / "release.json").write_text(json.dumps({"engine": "a" * 40}))
    (candidate / "web/index.html").write_bytes(b"home")
    served = {"/": b"home"}
    for name in receive.CLIENT_FILES:
        (client / name).write_bytes(f"raw-{name}".encode())
        hosted_bytes = f"hosted-{name}".encode()
        (hosted / name).write_bytes(hosted_bytes)
        served["/client/v3/" + name] = hosted_bytes
    for checksum_name in receive.HOSTED_CHECKSUMS:
        asset_name = checksum_name.removesuffix(".sha256")
        digest_bytes = (hashlib.sha256((hosted / asset_name).read_bytes()).hexdigest() + "\n").encode("ascii")
        (hosted / checksum_name).write_bytes(digest_bytes)
        served["/client/v3/" + checksum_name] = digest_bytes

    redirects = {
        "/install.sh": (307, "/client/v3/install.sh"),
        "/install.ps1": (307, "/client/v3/install.ps1"),
    }

    class RedirectServer(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            code, loc = redirects.get(self.path, (404, ""))
            self.send_response(code)
            if loc:
                self.send_header("Location", loc)
            self.end_headers()

    with HTTPServer(("127.0.0.1", 0), RedirectServer) as server:
        origin = f"http://127.0.0.1:{server.server_port}"
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            monkeypatch.setattr(receive, "PUBLIC", origin)
            monkeypatch.setattr(receive, "fetch", lambda url: served[url.removeprefix(origin)])
            receive.verify("assets", candidate)

            # Serving raw channel bytes instead of hosted bytes at /client/v3/ must fail.
            with monkeypatch.context() as changed:
                changed.setitem(served, "/client/v3/install.sh", b"raw-install.sh")
                with pytest.raises(RuntimeError, match="production content mismatch"):
                    receive.verify("assets", candidate)

            # Drifting hosted checksum sidecar on public /client/v3/ must fail.
            with monkeypatch.context() as changed:
                changed.setitem(served, "/client/v3/install.sh.sha256", b"0" * 64 + b"\n")
                with pytest.raises(RuntimeError, match="production content mismatch"):
                    receive.verify("assets", candidate)

            # Missing or misdirected root /install.sh redirect must fail.
            with monkeypatch.context() as changed:
                changed.setitem(redirects, "/install.sh", (404, ""))
                with pytest.raises(RuntimeError, match="unexpected installer redirect"):
                    receive.verify("assets", candidate)
        finally:
            server.shutdown()
            thread.join()


@linux
def test_assets_switch_atomically_updates_and_rolls_back_web_symlink(tmp_path, monkeypatch):
    import fcntl

    monkeypatch.setattr(receive, "BASE", tmp_path)
    old_release = tmp_path / "releases" / ("a" * 40)
    new_release = tmp_path / "releases" / ("b" * 40)
    old_web = tmp_path / "web-releases" / "old-web"
    (old_release / "web").mkdir(parents=True)
    (new_release / "web").mkdir(parents=True)
    old_web.mkdir(parents=True)
    (tmp_path / "assets").symlink_to(old_release)
    (tmp_path / "web").symlink_to(old_web)
    monkeypatch.setattr(receive.time, "sleep", lambda _: None)

    def assert_web_lock_held():
        with (tmp_path / ".deploy-web.lock").open("a") as probe:
            with pytest.raises(BlockingIOError):
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def assert_web_lock_free():
        with (tmp_path / ".deploy-web.lock").open("a") as probe:
            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(probe, fcntl.LOCK_UN)

    # Second-stage switch failure (e.g., web-previous is an existing directory) rolls back assets.
    (tmp_path / "web-previous").mkdir()
    with pytest.raises(IsADirectoryError):
        receive.activate("assets", new_release)
    assert (tmp_path / "assets").resolve() == old_release
    assert (tmp_path / "web").resolve() == old_web
    assert_web_lock_free()
    (tmp_path / "web-previous").rmdir()

    # Failure during verify holds .deploy-web.lock across verify & rollback, restoring both links.
    orig_switch = receive.switch
    rollback_lock_checked = []

    def tracking_switch(link, target):
        if link == tmp_path / "assets" and target == old_release:
            assert_web_lock_held()
            rollback_lock_checked.append(True)
        return orig_switch(link, target)

    def failing_verify(*_args):
        assert_web_lock_held()
        raise RuntimeError("bad web")

    monkeypatch.setattr(receive, "switch", tracking_switch)
    monkeypatch.setattr(receive, "verify", failing_verify)
    with pytest.raises(RuntimeError, match="bad web"):
        receive.activate("assets", new_release)
    assert rollback_lock_checked == [True]
    assert (tmp_path / "assets").resolve() == old_release
    assert (tmp_path / "web").resolve() == old_web
    assert_web_lock_free()

    # Success holds .deploy-web.lock during verify, switches both links, and releases lock afterwards.
    verify_lock_checked = []

    def passing_verify(*_args):
        assert_web_lock_held()
        verify_lock_checked.append(True)

    monkeypatch.setattr(receive, "switch", orig_switch)
    monkeypatch.setattr(receive, "verify", passing_verify)
    receive.activate("assets", new_release)
    assert verify_lock_checked == [True]
    assert (tmp_path / "assets").resolve() == new_release
    assert (tmp_path / "assets-previous").resolve() == old_release
    assert (tmp_path / "web").resolve() == new_release / "web"
    assert (tmp_path / "web-previous").resolve() == old_web
    assert_web_lock_free()


@pytest.fixture
def activation_tree(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    monkeypatch.setattr(receive.time, "sleep", lambda _: None)
    a, b, c, d = [tmp_path / "releases" / (letter * 40) for letter in "abcd"]
    for index, release in enumerate((a, b, c, d), 1):
        (release / "web").mkdir(parents=True)
        os.utime(release, (index, index))
    for name, release in {"host": d, "host-previous": c, "assets": b, "web": b / "web"}.items():
        (tmp_path / name).symlink_to(release.relative_to(tmp_path))
    return a, b, c, d


def _activation_links(root):
    return {p.name: p.readlink() for p in root.iterdir() if p.is_symlink()}


@linux
@pytest.mark.parametrize("history", [False, True])
def test_failed_assets_retries_preserve_links_and_retention(tmp_path, monkeypatch, activation_tree, history):
    a, b, _, d = activation_tree
    if history:
        (tmp_path / "assets-previous").symlink_to(a.relative_to(tmp_path))
        (tmp_path / "web-previous").symlink_to((a / "web").relative_to(tmp_path))
    before = _activation_links(tmp_path)
    review = receive.retention_report()["review_releases"]
    assert review == ([] if history else [a.name])
    attempts = []

    def verify(component, target):
        attempts.append(component)
        assert target == d == (tmp_path / "assets").resolve()
        assert (tmp_path / "web").resolve() == d / "web"
        assert (tmp_path / "web-previous").resolve() == b / "web"
        assert _activation_links(tmp_path).get("assets-previous") == before.get("assets-previous")
        raise RuntimeError("bad candidate")

    monkeypatch.setattr(receive, "verify", verify)
    for _ in range(2):
        with pytest.raises(RuntimeError, match="bad candidate"):
            receive.activate("assets", d)
        assert _activation_links(tmp_path) == before
        assert receive.retention_report()["review_releases"] == review
    assert attempts == ["assets"] * 20


@linux
@pytest.mark.parametrize("failed_link", ["web-previous", "assets", "web", "assets-previous"])
@pytest.mark.parametrize("after_rename", [False, True])
def test_partial_assets_switch_restores_links(tmp_path, monkeypatch, activation_tree, failed_link, after_rename):
    a, b, _, d = activation_tree
    receive.switch(tmp_path / "web", "assets/web")
    if after_rename:
        (tmp_path / "assets-previous").symlink_to(a)
        (tmp_path / "web-previous").symlink_to(a / "web")
    before = _activation_links(tmp_path)
    verified = []
    monkeypatch.setattr(receive, "verify", lambda *_: verified.append(True))
    original_replace = os.replace

    def replace(src, dst):
        # The web link can follow assets, so old sessions need B even before this rename.
        if dst.name == "assets":
            assert (tmp_path / "web-previous").resolve() == b / "web"
        if dst.name == failed_link:
            monkeypatch.setattr(os, "replace", original_replace)
            if after_rename:
                original_replace(src, dst)
            raise OSError("injected switch failure")
        original_replace(src, dst)

    monkeypatch.setattr(os, "replace", replace)
    with pytest.raises(OSError, match="injected switch failure"):
        receive.activate("assets", d)
    assert verified == ([True] if failed_link == "assets-previous" else [])
    assert _activation_links(tmp_path) == before


@linux
def test_web_only_migration_preserves_assets_history(tmp_path, monkeypatch, activation_tree):
    a, _, _, d = activation_tree
    old_web = tmp_path / "web-releases/old"
    old_web.mkdir(parents=True)
    receive.switch(tmp_path / "assets", d)
    receive.switch(tmp_path / "web", old_web)
    (tmp_path / "assets-previous").symlink_to(a)
    before = _activation_links(tmp_path)

    def fail(*_):
        raise RuntimeError("bad web")

    monkeypatch.setattr(receive, "verify", fail)
    with pytest.raises(RuntimeError, match="bad web"):
        receive.activate("assets", d)
    assert _activation_links(tmp_path) == before
    monkeypatch.setattr(receive, "verify", lambda *_: None)
    receive.activate("assets", d)
    receive.activate("assets", d)
    assert (tmp_path / "web").readlink() == d / "web"
    assert (tmp_path / "web-previous").readlink() == old_web
    assert (tmp_path / "assets-previous").readlink() == a


@linux
def test_host_migration_commits_previous_after_verification(tmp_path, monkeypatch, activation_tree):
    _, _, c, d = activation_tree
    old = tmp_path / "host-releases/old"
    old.mkdir(parents=True)
    for release in (old, d):
        (release / "release.json").write_text(json.dumps({"engine": d.name}))
    receive.switch(tmp_path / "host", old.relative_to(tmp_path))
    before = _activation_links(tmp_path)
    calls = []

    def run(args, check):
        calls.append((args[1], (tmp_path / "host").resolve()))

    def verify(*_):
        assert (tmp_path / "host-previous").resolve() == c
        if len(calls) == 1:
            raise RuntimeError("bad host")

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify", verify)
    with pytest.raises(RuntimeError, match="bad host"):
        receive.activate("host", d, expected_current=d.name)
    assert calls == [("restart", d), ("restart", old), ("is-active", old)]
    assert _activation_links(tmp_path) == before
    receive.activate("host", d, expected_current=d.name)
    assert calls[-1] == ("restart", d)
    assert (tmp_path / "host-previous").readlink() == old


@linux
@pytest.mark.parametrize("failure", ["transient", "persistent", "nonzero"])
def test_host_mcp_activation_retry(tmp_path, monkeypatch, activation_tree, capsys, failure):
    from types import SimpleNamespace

    target, _, history, old = activation_tree
    before = _activation_links(tmp_path)
    started = now = 100.0
    calls = []
    timeouts = []

    def sleep(delay):
        nonlocal now
        calls.append(("sleep", delay))
        now += delay

    def run(command, **kwargs):
        nonlocal now
        if command[0] == "systemctl":
            calls.append((command[1], (tmp_path / "host").resolve()))
            return subprocess.CompletedProcess(command, 0)
        assert command[:3] == ["runuser", "-u", "proofmesh-smoke"]
        assert (tmp_path / "host-previous").resolve() == history
        methods = [json.loads(line)["method"] for line in kwargs["input"].splitlines()]
        assert methods == ["initialize", "tools/list"]
        calls.append(("MCP", (tmp_path / "host").resolve()))
        timeouts.append(kwargs["timeout"])
        if failure == "nonzero" and len(timeouts) == 1:
            raise subprocess.CalledProcessError(1, command)
        if failure == "persistent" or len(timeouts) == 1:
            now += kwargs["timeout"]
            raise subprocess.TimeoutExpired(command, kwargs["timeout"], output=b"private output")
        tools = [{"name": name} for name in ("claim_node", "submit_proof", "get_verification_job")]
        reply = '{"id":1,"result":{}}\n' + json.dumps({"id": 2, "result": {"tools": tools}})
        return subprocess.CompletedProcess(command, 0, reply)

    # Preserve the MCP response parser and activation transaction. No live probes or restarts.
    monkeypatch.setattr(receive, "time", SimpleNamespace(monotonic=lambda: now, sleep=sleep))
    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify", lambda component, path: receive.check_mcp(path))
    expected = [("restart", target), ("MCP", target), ("sleep", 2), ("MCP", target)]
    if failure == "persistent":
        with pytest.raises(subprocess.TimeoutExpired):
            receive.activate("host", target)
        expected += [("restart", old), ("is-active", old)]
        assert _activation_links(tmp_path) == before
        assert now - started == 60
    else:
        receive.activate("host", target)
        assert (tmp_path / "host").resolve() == target
        assert (tmp_path / "host-previous").resolve() == old
    assert calls == expected
    assert timeouts == ([30, 30] if failure == "nonzero" else [30, 28])
    diagnostics = capsys.readouterr().err
    if failure != "nonzero":
        assert "MCP" in diagnostics and "30.0s remaining" in diagnostics
        assert "private output" not in diagnostics and str(receive.SMOKE_TOKEN) not in diagnostics


@linux
@pytest.mark.parametrize("elapsed, expected", [(30, ["MCP", 2]), (58, ["MCP"])])
def test_mcp_timeout_skips_retry_without_time(tmp_path, monkeypatch, elapsed, expected):
    from types import SimpleNamespace

    now = 0
    calls = []

    def run(command, **kwargs):
        nonlocal now
        calls.append("MCP")
        # Process cleanup can return control after the subprocess timeout.
        now += elapsed
        raise subprocess.TimeoutExpired(command, kwargs["timeout"])

    def sleep(delay):
        nonlocal now
        calls.append(delay)
        now += 31  # The scheduler woke us after the deadline.

    monkeypatch.setattr(receive, "time", SimpleNamespace(monotonic=lambda: now, sleep=sleep))
    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(subprocess.TimeoutExpired):
        receive.check_mcp(tmp_path)
    assert calls == expected


@linux
def test_host_verify_checks_pure_rust_runtime_without_retired_compat_service(tmp_path, monkeypatch):
    sha = "a" * 40
    target = tmp_path / "releases" / sha
    (target / "bin").mkdir(parents=True)
    exe = target / "bin/pm-host"
    exe.write_bytes(b"host")
    (target / "release.json").write_text(json.dumps({"engine": sha, "version": "4.2.0"}))

    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "12345\n")
    monkeypatch.setattr(Path, "samefile", lambda self, other: self == exe and other == "/proc/12345/exe")
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda args, **kw: pytest.fail(f"unexpected subprocess call: {args}"),
    )
    runtime_payload = {"version": "4.2.0", "commit": sha, "github_login": True}
    monkeypatch.setattr(
        receive,
        "fetch",
        lambda url, **kw: json.dumps(runtime_payload).encode() if url.endswith("/api/runtime") else b"{}",
    )
    monkeypatch.setattr(receive, "check_cluster", lambda origin: None)
    monkeypatch.setattr(receive, "check_root_installer_redirects", lambda origin: None)
    monkeypatch.setattr(receive, "check_mcp", lambda path: None)
    monkeypatch.setattr(receive, "check_github", lambda origin: None)

    receive.verify("host", target)

    info = {"engine": sha, "version": "4.2.0", "production_origin": FIXTURE_PRODUCTION_ORIGIN}
    (target / "release.json").write_text(json.dumps(info))
    runtime_payload.update(installer_origin=FIXTURE_PRODUCTION_ORIGIN, installer_channel="dev")
    with pytest.raises(RuntimeError, match="installer origin or channel"):
        receive.verify("host", target)
    runtime_payload["installer_channel"] = "stable"
    receive.verify("host", target)

    runtime_payload["commit"] = "b" * 40
    with pytest.raises(RuntimeError, match="wrong runtime commit"):
        receive.verify("host", target)


@linux
def test_receive_writes_host_env_and_retention_protects_web_release(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    old = "a" * 40
    new = "b" * 40
    releases = tmp_path / "releases"
    releases.mkdir()
    old_dir = releases / old
    old_dir.mkdir()
    (old_dir / "release.json").write_text(json.dumps({"engine": old}))
    (tmp_path / "host").symlink_to(old_dir)
    (tmp_path / "assets").symlink_to(old_dir)

    monkeypatch.setattr(receive, "unpack", unpack_host_receipt)
    monkeypatch.setattr(receive, "check_release", lambda _stage, _sha: None)
    monkeypatch.setattr(receive, "check_smoke_identity", lambda: None)
    monkeypatch.setattr(receive, "preflight", lambda _stage: None)
    monkeypatch.setattr(receive, "require_space", lambda *_a: None)
    monkeypatch.setattr(receive, "activate", lambda _comp, _target, **_kw: None)

    with monkeypatch.context() as mismatch:
        mismatch.setattr(receive, "trusted_oauth_origin", lambda: "https://other.example.invalid")
        mismatch.setattr(receive, "check_smoke_identity", lambda: pytest.fail("unexpected smoke"))
        mismatch.setattr(receive, "_check_mcp_once", lambda *_: pytest.fail("unexpected MCP"))
        with pytest.raises(ValueError, match="trusted OAuth origin"):
            receive.receive(f"host {old} {new}", io.BytesIO())
        with pytest.raises(ValueError, match="trusted OAuth origin"):
            REAL_CHECK_MCP(old_dir)
        assert (tmp_path / "host").resolve() == old_dir and list(releases.iterdir()) == [old_dir]

    receive.receive(f"host {old} {new}", io.BytesIO())
    host_env = releases / new / "host.env"
    assert host_env.read_text(encoding="utf-8") == (
        f"PROOFMESH_BUILD_COMMIT={new}\n"
        f"PROOFMESH_INSTALLER_ORIGIN={FIXTURE_PRODUCTION_ORIGIN}\n"
        "PROOFMESH_INSTALLER_CHANNEL=stable\n"
    )
    assert host_env.stat().st_mode & 0o777 == 0o644

    # Retention report protects a release referenced via web -> releases/<sha>/web.
    (releases / new / "web").mkdir()
    (tmp_path / "web").symlink_to(releases / new / "web")
    (tmp_path / "backups").mkdir()
    for idx in range(4):
        d = releases / f"{idx:040x}"
        d.mkdir()
        os.utime(d, (1000 + idx, 1000 + idx))
    os.utime(releases / new, (1, 1))
    report = receive.retention_report()
    assert new not in report["review_releases"]


@linux
def test_github_gate_requires_session_callback_and_public_redirect(monkeypatch):
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread
    from urllib.error import HTTPError
    from urllib.parse import urlencode
    import secrets

    state = secrets.token_urlsafe()
    params = {
        "state": state, "client_id": secrets.token_hex(8),
        "code_challenge_method": "S256", "code_challenge": secrets.token_urlsafe(),
        "redirect_uri": receive.PUBLIC + "/auth/github/callback",
    }
    statuses = {"/auth/github/session": 200, "/auth/github/callback": 403}

    class Login(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            if self.path == "/auth/github/start":
                self.send_response(302)
                self.send_header("Location", "https://github.com/login/oauth/authorize?" + urlencode(params))
                self.send_header("Set-Cookie", f"__Host-proofmesh_state={state}; Secure; Path=/; HttpOnly")
                self.end_headers()
                return
            self.send_response(statuses.get(self.path, 200))
            self.end_headers()
            if self.path == "/api/web/bootstrap":
                self.wfile.write(b'{"github_enabled":true,"open_registration":true}')
            elif self.path == "/auth/github/session":
                self.wfile.write(b'{"login":null,"bound":false}')

    with HTTPServer(("127.0.0.1", 0), Login) as server:
        origin = f"http://127.0.0.1:{server.server_port}"
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            receive.check_github(origin)
            with monkeypatch.context() as changed:
                changed.setitem(statuses, "/auth/github/session", 404)
                with pytest.raises(HTTPError):
                    receive.check_github(origin)
            with monkeypatch.context() as changed:
                changed.setitem(statuses, "/auth/github/callback", 404)
                with pytest.raises(RuntimeError, match="callback"):
                    receive.check_github(origin)
            params["redirect_uri"] = "https://staging.example/auth/github/callback"
            with pytest.raises(RuntimeError, match="redirect"):
                receive.check_github(origin)
        finally:
            server.shutdown()
            thread.join()


def _write_deploy_stub(path: Path, contents: str) -> None:
    path.write_text(contents)
    path.chmod(0o755)


def _run_failed_staging_deploy(
    tmp_path: Path, prior_target: Path | None, *, regular_file: bool = False
) -> tuple[Path, subprocess.CompletedProcess[bytes]]:
    base_dir = tmp_path / "proofmesh"
    bin_dir = base_dir / "bin"
    worker_dir = base_dir / "worker"
    bin_dir.mkdir(parents=True, exist_ok=True)
    (worker_dir / "releases").mkdir(parents=True, exist_ok=True)

    if regular_file:
        (bin_dir / "pm-host").write_text("unmanaged")
    elif prior_target is not None:
        prior_target.write_text("old pm-host")
        prior_target.chmod(0o755)
        (bin_dir / "pm-host").symlink_to(prior_target)

    fake_commands = tmp_path / "fake-commands"
    fake_commands.mkdir()
    _write_deploy_stub(
        fake_commands / "install",
        """#!/usr/bin/env bash
set -eu
source="${@: -2:1}"
destination="${@: -1}"
cp "$source" "$destination"
chmod 0755 "$destination" 2>/dev/null || true
""",
    )
    _write_deploy_stub(fake_commands / "chown", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(fake_commands / "su", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(fake_commands / "runuser", '#!/bin/sh\nshift 3\nexec "$@"\n')
    _write_deploy_stub(fake_commands / "systemctl", "#!/bin/sh\nexit 1\n")
    _write_deploy_stub(fake_commands / "journalctl", "#!/bin/sh\nexit 0\n")

    server_env = tmp_path / "server.env"
    host_env = tmp_path / "host.env"
    server_env.write_text("DATABASE_URL=unused\n")
    host_env.write_text("")

    archive_root = tmp_path / "archive"
    (archive_root / "bin").mkdir(parents=True)
    (archive_root / "worker").mkdir()
    staged_binary = archive_root / "bin" / "pm-host"
    staged_binary.write_text("candidate pm-host")
    staged_binary.chmod(0o755)
    worker = archive_root / "worker" / "pm-worker"
    _write_deploy_stub(worker, "#!/bin/sh\nprintf '%s\\n' 'worker-test-version'\n")
    (archive_root / "worker" / "worker-bundle.json").write_text("{}\n")
    (archive_root / "worker" / "pm-worker.sha256").write_text(
        subprocess.check_output(["sha256sum", "pm-worker"], cwd=archive_root / "worker", text=True)
    )
    (archive_root / "bin" / "pm-host.sha256").write_text(
        subprocess.check_output(["sha256sum", "pm-host"], cwd=archive_root / "bin", text=True)
    )
    archive = tmp_path / "release.tar.gz"
    subprocess.run(["tar", "-czf", str(archive), "-C", str(archive_root), "bin", "worker"], check=True)

    deployed_script = tmp_path / "proofmesh-host-deploy.sh"
    script_text = (ROOT / "deploy" / "proofmesh-host-deploy.sh").read_text()
    for old, new in {
        'BASE_DIR="/opt/proofmesh"': f'BASE_DIR={base_dir.as_posix()!r}',
        'SERVER_ENV="/etc/proofmesh/server.env"': f'SERVER_ENV={server_env.as_posix()!r}',
        'HOST_ENV="/etc/proofmesh/pm-host.env"': f'HOST_ENV={host_env.as_posix()!r}',
    }.items():
        assert old in script_text
        script_text = script_text.replace(old, new)
    _write_deploy_stub(deployed_script, script_text)

    result = subprocess.run(
        [str(deployed_script), "abcdef123456"],
        input=archive.read_bytes(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "PATH": f"{fake_commands}{os.pathsep}{os.environ['PATH']}"},
        check=False,
    )
    return bin_dir / "pm-host", result


@linux
def test_failed_first_install_removes_candidate_symlink(tmp_path):
    live_link, result = _run_failed_staging_deploy(tmp_path, prior_target=None)

    assert result.returncode != 0
    assert b"rolling back to none" in result.stderr
    assert not list(live_link.parent.glob("pm-host-*"))
    assert not list((tmp_path / "proofmesh/worker/releases").iterdir())
    assert not live_link.exists()
    assert not live_link.is_symlink()
    assert not (live_link.parent / "pm-host.release").exists()


@linux
def test_failed_upgrade_restores_previous_binary_symlink(tmp_path):
    old_binary = tmp_path / "proofmesh" / "bin" / "pm-host-old"
    old_release = tmp_path / "proofmesh" / "bin" / "pm-host.release"
    old_release.parent.mkdir(parents=True, exist_ok=True)
    old_release.write_text("sha=111111111111\ndeployed_at=2026-12-20T06:00:00Z\n")
    live_link, result = _run_failed_staging_deploy(tmp_path, prior_target=old_binary)

    assert result.returncode != 0
    assert live_link.is_symlink()
    assert b"rolling back to" in result.stderr
    assert live_link.resolve(strict=True) == old_binary
    assert old_binary.read_text() == "old pm-host"
    assert old_release.read_text() == "sha=111111111111\ndeployed_at=2026-12-20T06:00:00Z\n"


@linux
def test_staging_deploy_preserves_unmanaged_binary(tmp_path):
    live, result = _run_failed_staging_deploy(tmp_path, prior_target=None, regular_file=True)
    assert result.returncode != 0
    assert b"Refusing to replace non-symlink" in result.stderr
    assert not live.is_symlink()
    assert live.read_text() == "unmanaged"


def _run_staging_deploy_archive(
    tmp_path: Path,
    *,
    worker_files: dict[str, bytes],
    systemctl_ok: bool = True,
    migration_marker: str | None = None,
    command_failure: str | None = None,
) -> tuple[Path, subprocess.CompletedProcess[bytes]]:
    base_dir = tmp_path / "proofmesh"
    bin_dir = base_dir / "bin"
    worker_dir = base_dir / "worker"
    bin_dir.mkdir(parents=True, exist_ok=True)
    (worker_dir / "releases").mkdir(parents=True, exist_ok=True)
    if migration_marker is not None:
        (base_dir / ".host-migration-window").write_text(migration_marker)
        (base_dir / ".host-migration-window").chmod(0o600)
    if command_failure == "pending":
        (base_dir / ".host-migration-pending").write_text("incomplete")
    event_log = base_dir / "deploy-events.log"
    event_log.write_text("")

    fake_commands = tmp_path / "fake-commands"
    fake_commands.mkdir()
    _write_deploy_stub(
        fake_commands / "install",
        """#!/usr/bin/env bash
set -eu
mode=""
while [ "$#" -gt 2 ]; do
  case "$1" in
    -m) mode="$2"; shift 2 ;;
    -o|-g) shift 2 ;;
    *) shift ;;
  esac
done
cp "$1" "$2"
if [ -n "$mode" ]; then
  chmod "$mode" "$2"
fi
""",
    )
    _write_deploy_stub(fake_commands / "chown", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(
        fake_commands / "su",
        "#!/bin/sh\n"
        f"echo su:$* >> {str(event_log)!r}\n"
        f"case \"$*\" in *--check-migrations*) [ \"{command_failure or ''}\" != check ] ;; "
        f"*--migrate*) [ \"{command_failure or ''}\" != migrate ] ;; *) exit 0 ;; esac\n",
    )
    _write_deploy_stub(fake_commands / "runuser", '#!/bin/sh\nshift 3\nexec "$@"\n')
    _write_deploy_stub(
        fake_commands / "systemctl",
        "#!/bin/sh\n"
        f"echo systemctl:$* >> {str(event_log)!r}\n"
        f"if [ \"{command_failure or ''}\" = stop ] && [ \"$1\" = stop ]; then exit 1; fi\n"
        f"if [ \"{command_failure or ''}\" = restart ] && [ \"$1\" = restart ]; then exit 1; fi\n"
        f"if [ \"{systemctl_ok}\" = False ] && [ \"$1\" = restart ]; then exit 1; fi\nexit 0\n",
    )
    _write_deploy_stub(
        fake_commands / "pg_dump",
        "#!/bin/sh\n"
        f"echo pg_dump:$* >> {str(event_log)!r}\n"
        f"[ \"{command_failure or ''}\" != dump ] || exit 1\n"
        "printf 'isolated staging dump'\n",
    )
    _write_deploy_stub(
        fake_commands / "pg_restore",
        "#!/bin/sh\n"
        f"echo pg_restore:$* >> {str(event_log)!r}\n"
        f"[ \"{command_failure or ''}\" != restore-list ] || exit 1\n"
        "cat >/dev/null\n",
    )
    _write_deploy_stub(fake_commands / "journalctl", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(fake_commands / "curl", f"#!/bin/sh\nexit {int(command_failure == 'health')}\n")
    _write_deploy_stub(fake_commands / "sleep", "#!/bin/sh\nexit 0\n")

    server_env = tmp_path / "server.env"
    host_env = tmp_path / "host.env"
    server_env.write_text("DATABASE_URL=unused\n")
    host_env.write_text("")

    archive_root = tmp_path / "archive"
    (archive_root / "bin").mkdir(parents=True)
    (archive_root / "worker").mkdir()
    staged_binary = archive_root / "bin" / "pm-host"
    staged_binary.write_text("candidate pm-host")
    (archive_root / "bin" / "pm-host.sha256").write_text(
        f"{hashlib.sha256(staged_binary.read_bytes()).hexdigest()}  bin/pm-host\n"
    )
    (archive_root / "worker" / "worker-bundle.json").write_text("{}\n")
    for rel, content in worker_files.items():
        (archive_root / "worker" / rel).write_bytes(content)

    archive = tmp_path / "release.tar.gz"
    subprocess.run(["tar", "-czf", str(archive), "-C", str(archive_root), "bin", "worker"], check=True)

    deployed_script = tmp_path / "proofmesh-host-deploy.sh"
    script_text = (ROOT / "deploy" / "proofmesh-host-deploy.sh").read_text()
    for old, new in {
        'BASE_DIR="/opt/proofmesh"': f'BASE_DIR={base_dir.as_posix()!r}',
        'SERVER_ENV="/etc/proofmesh/server.env"': f'SERVER_ENV={server_env.as_posix()!r}',
        'HOST_ENV="/etc/proofmesh/pm-host.env"': f'HOST_ENV={host_env.as_posix()!r}',
    }.items():
        assert old in script_text
        script_text = script_text.replace(old, new)
    _write_deploy_stub(deployed_script, script_text)

    result = subprocess.run(
        [str(deployed_script), "abcdef123456"],
        input=archive.read_bytes(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "PATH": f"{fake_commands}{os.pathsep}{os.environ['PATH']}"},
        check=False,
    )
    return base_dir, result


def _assert_staging_receipts(directory, result, mode):
    digest = hashlib.sha256((directory / "proofmesh-host-deploy.sh").read_bytes()).hexdigest()
    receipts = [line for line in result.stdout.decode().splitlines() if line.startswith("STAGING_")]
    expected = [f"STAGING_RECEIVER sha256={digest} release=abcdef123456"]
    if mode is not None:
        expected.append(f"STAGING_MIGRATION mode={mode}")
    assert receipts == expected


@linux
def test_staging_deploy_accepts_pm_worker_binary(tmp_path):
    payload = b"#!/bin/sh\nprintf 'pm-worker 3.0.0\\n'\n"
    digest = f"{hashlib.sha256(payload).hexdigest()}  pm-worker\n".encode()
    base_dir, result = _run_staging_deploy_archive(
        tmp_path,
        worker_files={"pm-worker": payload, "pm-worker.sha256": digest},
    )
    assert result.returncode == 0, result.stderr.decode()
    _assert_staging_receipts(tmp_path, result, "check-only")
    assert b"DEPLOY_OK sha=abcdef123456" in result.stdout
    installed = (base_dir / "worker" / "current" / "pm-worker").resolve(strict=True)
    assert installed.read_bytes() == payload
    assert installed.stat().st_mode & 0o777 == 0o755
    digest_installed = (base_dir / "worker" / "current" / "pm-worker.sha256").resolve(strict=True)
    assert digest_installed.stat().st_mode & 0o777 == 0o644
    release_marker = (base_dir / "bin" / "pm-host.release").read_text()
    assert "sha=abcdef123456\n" in release_marker
    assert "deployed_at=" in release_marker


@linux
def test_staging_migration_window_backs_up_before_ddl_and_verifies_before_restart(tmp_path):
    payload = b"#!/bin/sh\nprintf 'pm-worker 3.0.0\\n'\n"
    base, result = _run_staging_deploy_archive(
        tmp_path,
        worker_files={"pm-worker": payload, "pm-worker.sha256": f"{hashlib.sha256(payload).hexdigest()}  pm-worker\n".encode()},
        migration_marker="abcdef123456",
    )
    assert result.returncode == 0, result.stderr.decode()
    _assert_staging_receipts(tmp_path, result, "approved")
    assert result.stdout.index(b"Verified pre-migration archive catalog") < result.stdout.index(
        b"STAGING_MIGRATION mode=approved"
    ) < result.stdout.index(b"DEPLOY_OK")
    events = (base / "deploy-events.log").read_text().splitlines()
    assert events[0] == "systemctl:is-active --quiet pm-host.service"
    dump = next(i for i, event in enumerate(events) if event.startswith("pg_dump:"))
    restore = next(i for i, event in enumerate(events) if event.startswith("pg_restore:--list"))
    migrate = next(i for i, event in enumerate(events) if "--migrate" in event)
    checks = [i for i, event in enumerate(events) if "--check-migrations" in event]
    restart = next(i for i, event in enumerate(events) if event.startswith("systemctl:restart pm-host.service"))
    assert len(checks) == 1
    assert events.index("systemctl:stop pm-host.service") < dump < restore < migrate < checks[0] < restart
    assert not (base / ".host-migration-window").exists()
    assert not (base / ".host-migration-pending").exists()
    backups = list((base / "backups").glob("*.dump"))
    assert len(backups) == 1 and backups[0].read_bytes() == b"isolated staging dump"
    assert not list((base / "backups").glob("*.partial"))


@linux
def test_staging_migration_window_rejects_wrong_sha_before_commands(tmp_path):
    payload = b"#!/bin/sh\nprintf 'pm-worker 3.0.0\\n'\n"
    base, result = _run_staging_deploy_archive(
        tmp_path,
        worker_files={"pm-worker": payload, "pm-worker.sha256": f"{hashlib.sha256(payload).hexdigest()}  pm-worker\n".encode()},
        migration_marker="abcdef123456-other",
    )
    assert result.returncode != 0
    _assert_staging_receipts(tmp_path, result, None)
    events = (base / "deploy-events.log").read_text()
    assert not events.strip()
    assert (base / ".host-migration-window").read_text() == "abcdef123456-other"


@linux
def test_staging_migration_window_failures_preserve_rollback_boundary(tmp_path):
    payload = b"#!/bin/sh\nprintf 'pm-worker 3.0.0\\n'\n"
    worker_files = {"pm-worker": payload, "pm-worker.sha256": f"{hashlib.sha256(payload).hexdigest()}  pm-worker\n".encode()}
    base, result = _run_staging_deploy_archive(tmp_path / "online-check", worker_files=worker_files, command_failure="check")
    assert result.returncode != 0
    _assert_staging_receipts(tmp_path / "online-check", result, "check-only")
    events = (base / "deploy-events.log").read_text()
    assert "--check-migrations" in events and "systemctl:" not in events and "--migrate" not in events
    assert "pg_dump:" not in events and b"DEPLOY_OK" not in result.stdout
    base, result = _run_staging_deploy_archive(
        tmp_path / "pending", worker_files=worker_files, command_failure="pending"
    )
    assert result.returncode != 0 and "recovery pending" in result.stderr.decode()
    _assert_staging_receipts(tmp_path / "pending", result, None)
    assert not (base / "deploy-events.log").read_text()
    for stage in ("stop", "dump", "restore-list"):
        base, result = _run_staging_deploy_archive(tmp_path / stage, worker_files=worker_files,
                                                   migration_marker="abcdef123456", command_failure=stage)
        assert result.returncode != 0
        _assert_staging_receipts(tmp_path / stage, result, None)
        events = (base / "deploy-events.log").read_text()
        assert "--migrate" not in events and "systemctl:restart" not in events
        assert not list((base / "backups").glob("*.partial"))
        assert not list((base / "backups").glob("*.dump"))
        assert (base / ".host-migration-window").exists()
        assert ("systemctl:start pm-host.service" in events) == (stage != "stop")
    for stage in ("migrate", "check", "restart", "health"):
        base, result = _run_staging_deploy_archive(tmp_path / stage, worker_files=worker_files,
                                                   migration_marker="abcdef123456", command_failure=stage)
        assert result.returncode != 0
        _assert_staging_receipts(tmp_path / stage, result, "approved")
        assert b"DEPLOY_OK" not in result.stdout
        events = (base / "deploy-events.log").read_text()
        assert "systemctl:stop" in events
        assert events.splitlines().count("systemctl:restart pm-host.service") == int(stage in ("restart", "health"))
        assert "systemctl:start pm-host.service" not in events
        assert events.strip().endswith("systemctl:stop pm-host.service")
        assert (base / ".host-migration-pending").exists()
        assert len(list((base / "backups").glob("*.dump"))) == 1


@linux
def test_staging_deploy_rejects_legacy_or_corrupt_worker_archive(tmp_path):
    native = b"#!/bin/sh\nprintf 'pm-worker 3.0.0\\n'\n"
    legacy = b"legacy zipapp"
    _, legacy_only = _run_staging_deploy_archive(
        tmp_path / "legacy_only",
        worker_files={
            "worker.pyz": legacy,
            "worker.pyz.sha256": f"{hashlib.sha256(legacy).hexdigest()}  worker.pyz\n".encode(),
        },
    )
    assert legacy_only.returncode != 0
    assert b"retired legacy worker/worker.pyz" in legacy_only.stderr

    _, both = _run_staging_deploy_archive(
        tmp_path / "both",
        worker_files={
            "pm-worker": native,
            "pm-worker.sha256": f"{hashlib.sha256(native).hexdigest()}  pm-worker\n".encode(),
            "worker.pyz": legacy,
            "worker.pyz.sha256": f"{hashlib.sha256(legacy).hexdigest()}  worker.pyz\n".encode(),
        },
    )
    assert both.returncode != 0
    assert b"retired legacy worker/worker.pyz" in both.stderr

    _, bad_sha = _run_staging_deploy_archive(
        tmp_path / "bad_sha",
        worker_files={
            "pm-worker": native,
            "pm-worker.sha256": f"{'0' * 64}  pm-worker\n".encode(),
        },
    )
    assert bad_sha.returncode != 0
    assert b"pm-worker sha256 mismatch" in bad_sha.stderr


@linux
def test_receive_unpack_chmods_native_pm_worker_only(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        for rel, body in (
            ("bin/pm-host", b"host"),
            ("worker/pm-worker", b"worker"),
            ("worker/pm-worker.sha256", b"digest"),
            ("worker/worker-bundle.json", b"{}\n"),
        ):
            item = tarfile.TarInfo("./" + rel)
            item.size = len(body)
            item.mode = 0o644
            archive.addfile(item, io.BytesIO(body))
    stream.seek(0)
    receive.unpack(stream, tmp_path)
    assert (tmp_path / "bin/pm-host").stat().st_mode & 0o777 == 0o755
    assert (tmp_path / "worker/pm-worker").stat().st_mode & 0o777 == 0o755
    assert os.access(tmp_path / "worker/pm-worker", os.X_OK)
    assert not os.access(tmp_path / "worker/pm-worker.sha256", os.X_OK)
    assert not os.access(tmp_path / "worker/worker-bundle.json", os.X_OK)


def _web_receipt(stage):
    names = ["index.html", *sorted(p.relative_to(stage / "web").as_posix()
                                  for p in (stage / "web/assets").iterdir())]
    files = {name: stage / "web" / name for name in names}
    files["web-manifest.json"] = stage / "web-manifest.json"
    checksums = "".join(f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {name}\n"
                        for name, p in files.items()).encode()
    (stage / "web-sha256.txt").write_bytes(checksums)
    info = receive.read(stage / "release.json")
    info["web_sha256"] = hashlib.sha256(checksums).hexdigest()
    (stage / "release.json").write_text(json.dumps(info))


@pytest.fixture
def web_release(tmp_path):
    sha = "a" * 40
    stage = tmp_path / "releases" / sha
    manifest = {
        "index.html": {"file": "assets/main.js", "isEntry": True, "css": ["assets/main.css"],
                       "imports": ["shared"], "dynamicImports": ["workbench"]},
        "shared": {"file": "assets/shared.js"},
        "workbench": {"file": "assets/workbench.js", "isDynamicEntry": True,
                      "imports": ["shared"], "css": ["assets/lazy.css"]},
    }
    for rel, body in (
        ("release.json", json.dumps({"engine": sha, "version": "3.0.0", "client_version": "3.0.0",
                                    "production_origin": FIXTURE_PRODUCTION_ORIGIN}).encode()),
        ("worker/worker-bundle.json", json.dumps({"engine_commit": sha, "engine_version": "3.0.0"}).encode()),
        ("client/client-bundle.json", json.dumps({"client_version": "3.0.0"}).encode()),
        ("web-manifest.json", json.dumps(manifest).encode()),
        ("web/index.html", b'<script type="module" crossorigin src="/assets/main.js"></script>'
                           b'<link href="/assets/main.css" rel="stylesheet">'),
        ("web/assets/main.js", b'import "./shared.js"; import("./workbench.js")'),
        ("web/assets/shared.js", b"export const enabled = true"),
        ("web/assets/workbench.js", b'import "./shared.js"; export default "loaded"'),
        ("web/assets/main.css", b"body {color: blue}"),
        ("web/assets/lazy.css", b"main {color: black}"),
        ("client/install.sh", b"ok"),
        ("client/install.ps1", b"ok"),
        ("client/client.pyz", b"ok"),
        ("client/client.pyz.sha256", b"ok"),
        ("bin/pm-host", b"host"),
    ):
        target = stage / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(body)

    payload = b"payload-pm-worker"
    digest = f"{hashlib.sha256(payload).hexdigest()}  pm-worker\n".encode()
    (stage / "worker" / "pm-worker").write_bytes(payload)
    (stage / "worker" / "pm-worker.sha256").write_bytes(digest)
    _web_receipt(stage)
    return stage


@linux
def test_receive_check_release_verifies_pm_worker_digest_and_rejects_legacy(web_release):
    stage = web_release
    sha = stage.name
    digest = (stage / "worker/pm-worker.sha256").read_bytes()

    receive.check_release(stage, sha)

    # Reject digest mismatch.
    (stage / "worker" / "pm-worker.sha256").write_text(f"{'0' * 64}  pm-worker\n")
    with pytest.raises(ValueError, match="digest mismatch"):
        receive.check_release(stage, sha)

    # Restore valid digest, then reject retired legacy worker.pyz presence.
    (stage / "worker" / "pm-worker.sha256").write_bytes(digest)
    (stage / "worker" / "worker.pyz").write_bytes(b"legacy")
    with pytest.raises(ValueError, match="retired legacy worker artifact"):
        receive.check_release(stage, sha)
    (stage / "worker" / "worker.pyz").unlink()

    # Reject missing digest sidecar.
    (stage / "worker" / "pm-worker.sha256").unlink()
    with pytest.raises(ValueError, match="missing digest"):
        receive.check_release(stage, sha)
    (stage / "worker" / "pm-worker.sha256").write_bytes(digest)

    # Validate hosted same-origin web/client/v3 bundle and pure-hex checksum sidecars when present.
    hosted = stage / "web" / "client" / "v3"
    hosted.mkdir(parents=True)
    for name in receive.CLIENT_FILES:
        (hosted / name).write_bytes((stage / "client" / name).read_bytes())
    for checksum_name in receive.HOSTED_CHECKSUMS:
        asset_name = checksum_name.removesuffix(".sha256")
        digest_hex = hashlib.sha256((hosted / asset_name).read_bytes()).hexdigest()
        (hosted / checksum_name).write_text(f"{digest_hex}\n", encoding="utf-8")
    receive.check_release(stage, sha)
    # Reject sha256sum output with trailing filename.
    install_hex = hashlib.sha256((hosted / "install.sh").read_bytes()).hexdigest()
    (hosted / "install.sh.sha256").write_text(f"{install_hex}  install.sh\n", encoding="utf-8")
    with pytest.raises(ValueError, match="invalid hosted checksum format"):
        receive.check_release(stage, sha)
    (hosted / "install.sh.sha256").write_text(f"{install_hex}\n", encoding="utf-8")
    # Reject client.pyz drift between hosted and raw channel.
    (hosted / "client.pyz").write_bytes(b"drifted")
    with pytest.raises(ValueError, match="hosted and channel client.pyz mismatch"):
        receive.check_release(stage, sha)


@linux
@pytest.mark.skipif(not shutil.which("jq"), reason="jq is required on the deploy runner")
def test_web_build_receipt_survives_artifact_packaging_and_unpack(web_release, tmp_path, monkeypatch):
    # Run only the offline parts of the workflow and publish script with synthetic Vite output.
    jobs = yaml.safe_load((ROOT / ".github/workflows/production.yml").read_text())["jobs"]
    build = next(step["run"] for step in jobs["web"]["steps"] if "run" in step)
    assert "npm run build -- --manifest web-manifest.json" in build
    dist = tmp_path / "dist"
    shutil.copytree(web_release / "web", dist)
    shutil.copy(web_release / "web-manifest.json", dist)
    subprocess.run(["bash", "-euo", "pipefail", "-c", build[build.index("cd dist"):]],
                   cwd=tmp_path, check=True)
    (tmp_path / "candidate").mkdir()
    dist.rename(tmp_path / "candidate/production-web")
    stage = tmp_path / "stage"
    for folder in ("bin", "worker", "client"):
        shutil.copytree(web_release / folder, stage / folder)
    (tmp_path / "deploy/production").mkdir(parents=True)
    (tmp_path / "deploy/production/release.json").write_text("{}")
    publish = (ROOT / "deploy/production/publish.sh").read_text()
    package = publish[publish.index("cp -R candidate/production-web"):publish.index('mkdir "$stage/client"')]
    receipt = publish[publish.index('jq --arg engine "$GITHUB_SHA" --arg version'):
                      publish.index("require_tip\ntar -czf")]
    subprocess.run(["bash", "-euo", "pipefail", "-c", package + receipt], cwd=tmp_path, check=True,
                   env={"PATH": os.environ["PATH"], "stage": str(stage), "GITHUB_SHA": web_release.name,
                        "VERSION": "3.0.0", "IMAGE": "fixture", "digest": "fixture", "client_commit": "fixture",
                        "PROOFMESH_PRODUCTION_ORIGIN": FIXTURE_PRODUCTION_ORIGIN})
    assert not (stage / "web/web-manifest.json").exists()
    assert not (stage / "web/web-sha256.txt").exists()
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        archive.add(stage, arcname=".")
    stream.seek(0)
    dest = tmp_path / "unpacked"
    dest.mkdir()
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    receive.unpack(stream, dest)
    receive.check_release(dest, web_release.name)


@linux
@pytest.mark.parametrize("name", ["main.js", "main.css", "shared.js", "workbench.js", "lazy.css"])
def test_missing_web_asset_blocks_upload_and_later_cutover(web_release, tmp_path, monkeypatch, name):
    stage = web_release
    (tmp_path / "host").symlink_to(stage)
    monkeypatch.setattr(receive, "BASE", tmp_path)
    monkeypatch.setattr(receive, "verify", lambda *_: None)
    monkeypatch.setattr(receive, "activate", lambda *_: pytest.fail("broken build reached cutover"))
    (stage / "web/assets" / name).unlink()
    with pytest.raises(ValueError, match="missing or empty Web asset"):
        receive.check_release(stage, stage.name)
    with pytest.raises(ValueError, match="missing or empty Web asset"):
        receive.receive(f"assets {stage.name} {stage.name}", io.BytesIO())
    # Even a freshly computed checksum list cannot omit a Vite dependency.
    _web_receipt(stage)
    with pytest.raises(ValueError, match="missing Web digest"):
        receive.check_release(stage, stage.name)


@linux
@pytest.mark.parametrize("name", ["assets/../index.html", "/assets/main.js", "assets/main.js"])
def test_web_checksums_reject_invalid_or_duplicate_names(web_release, name):
    checksums = web_release / "web-sha256.txt"
    raw = checksums.read_bytes() + f"{'0' * 64}  {name}\n".encode()
    checksums.write_bytes(raw)
    info = receive.read(web_release / "release.json")
    info["web_sha256"] = hashlib.sha256(raw).hexdigest()
    (web_release / "release.json").write_text(json.dumps(info))
    with pytest.raises(ValueError, match="invalid Web checksum entry"):
        receive.check_release(web_release, web_release.name)


@linux
def test_web_build_rejects_stale_assets_and_inconsistent_or_missing_manifest(web_release):
    stage = web_release
    (stage / "web/assets/workbench.js").write_bytes(b"old build")
    with pytest.raises(ValueError, match="Web digest mismatch"):
        receive.check_release(stage, stage.name)
    html = stage / "web/index.html"
    html.write_bytes(html.read_bytes().replace(b"main.js", b"shared.js"))
    _web_receipt(stage)
    with pytest.raises(ValueError, match="Web entry does not match"):
        receive.check_release(stage, stage.name)
    manifest = stage / "web-manifest.json"
    data = receive.read(manifest)
    del data["workbench"]
    manifest.write_text(json.dumps(data))
    _web_receipt(stage)
    with pytest.raises(ValueError, match="missing Web module"):
        receive.check_release(stage, stage.name)
    manifest.unlink()
    (stage / "web-sha256.txt").unlink()
    with pytest.raises(ValueError, match="Web build checksums"):
        receive.verify_web(stage)
    info = receive.read(stage / "release.json")
    del info["web_sha256"]
    (stage / "release.json").write_text(json.dumps(info))
    with pytest.raises(ValueError, match="Web build checksums"):
        receive.check_release(stage, stage.name)


@linux
def test_web_cutover_verifies_gzip_mime_and_digest_and_rolls_back_on_spa_fallback(
    web_release, tmp_path, monkeypatch
):
    import gzip
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    stage = web_release
    served = {"/": ("text/html", (stage / "web/index.html").read_bytes())}
    for asset in (stage / "web/assets").iterdir():
        media = "text/css" if asset.suffix == ".css" else "text/javascript"
        served["/assets/" + asset.name] = (media, asset.read_bytes())
    for name in receive.CLIENT_FILES:
        served["/client/v3/" + name] = ("application/octet-stream", (stage / "client" / name).read_bytes())
    hits = set()

    class Site(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            hits.add(self.path)
            if self.path in ("/install.sh", "/install.ps1"):
                self.send_response(307)
                self.send_header("Location", "/client/v3" + self.path)
                self.end_headers()
                return
            media, body = served[self.path]
            self.send_response(200)
            self.send_header("Content-Type", media + "; charset=utf-8")
            self.send_header("Content-Encoding", "gzip")
            self.end_headers()
            self.wfile.write(gzip.compress(body))

    monkeypatch.setattr(receive, "BASE", tmp_path)
    monkeypatch.setattr(receive.time, "sleep", lambda _: None)
    old = tmp_path / "old"
    (old / "web").mkdir(parents=True)
    (tmp_path / "assets").symlink_to(old)
    (tmp_path / "web").symlink_to(old / "web")
    with HTTPServer(("127.0.0.1", 0), Site) as server:
        monkeypatch.setattr(receive, "PUBLIC", f"http://127.0.0.1:{server.server_port}")
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        thread.start()
        try:
            entry, lazy, css = "/assets/main.js", "/assets/workbench.js", "/assets/main.css"
            with monkeypatch.context() as changed:
                changed.setitem(served, lazy, served["/"])
                with pytest.raises(RuntimeError, match="unexpected Web response at " + lazy):
                    receive.activate("assets", stage)
                assert (tmp_path / "assets").resolve() == old
                assert (tmp_path / "web").resolve() == old / "web"
            for path, media, body, reason in (
                (entry, "application/javascript", b"old script", "production content mismatch"),
                (entry, "text/html", served[entry][1], "unexpected Web response"),
                (css, "text/plain", served[css][1], "unexpected Web response"),
                ("/", "text/html", b"old homepage", "production content mismatch"),
            ):
                with monkeypatch.context() as changed:
                    changed.setitem(served, path, (media, body))
                    with pytest.raises(RuntimeError, match=reason + " at " + path):
                        receive.verify("assets", stage)
            hits.clear()
            receive.activate("assets", stage)
            assert set(served) <= hits
            assert (tmp_path / "web").resolve() == stage / "web"
        finally:
            server.shutdown()
            thread.join()


def test_staging_deploy_workflows_contract():
    build_wf = yaml.load(
        (ROOT / ".github/workflows/build-host.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )
    build_job = build_wf["jobs"]["build"]
    assert build_job["timeout-minutes"] == "25"
    cache_step = next(
        step for step in build_job["steps"]
        if str(step.get("uses", "")).startswith("Swatinem/rust-cache@")
    )
    workspaces = cache_step["with"]["workspaces"]
    assert "rust -> target" in workspaces
    assert "independent-verifier -> target" in workspaces
    assemble_step = next(
        step for step in build_job["steps"]
        if "Assemble release archive" in str(step.get("name", ""))
    )
    assemble_run = assemble_step["run"]
    assert assemble_run.index("strip --strip-all") < assemble_run.index("sha256sum bin/pm-host")
    assert "GZIP=-9 tar -czf" in assemble_run
    assert "ldd" in assemble_run

    deploy_wf = yaml.load(
        (ROOT / ".github/workflows/deploy-staging.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )
    assert deploy_wf["concurrency"]["group"].startswith("deploy-staging-build-")
    assert deploy_wf["concurrency"]["cancel-in-progress"] == "true"
    assert "scripts/staging_smoke.sh" in deploy_wf["on"]["pull_request"]["paths"]
    skip_input = deploy_wf["on"]["workflow_dispatch"]["inputs"]["skip_rust_ci"]
    assert skip_input["type"] == "boolean"
    assert skip_input["default"] == "false"

    rust_job = deploy_wf["jobs"]["rust"]
    assert "inputs.skip_rust_ci" in rust_job["if"]

    deploy_job = deploy_wf["jobs"]["deploy"]
    assert deploy_job["timeout-minutes"] == "15"
    assert deploy_job["concurrency"] == {
        "group": "deploy-staging-host-ssh",
        "cancel-in-progress": "false",
    }
    assert "always()" in deploy_job["if"]
    assert "github.event_name == 'workflow_dispatch' && inputs.skip_rust_ci && needs.rust.result == 'skipped'" in deploy_job["if"]
    assert any(
        str(step.get("uses", "")).startswith("actions/checkout@")
        for step in deploy_job["steps"]
    )
    ssh_step = next(
        step for step in deploy_job["steps"]
        if step.get("name") == "Deploy release archive over SSH"
    )
    assert "-o Compression=no" in ssh_step["run"]
    assert "-o TCPKeepAlive=yes" in ssh_step["run"]
    smoke_step = next(
        step for step in deploy_job["steps"]
        if step.get("name") == "External health check"
    )
    assert "scripts/staging_smoke.sh" in smoke_step["run"]
    assert "EXPECTED_SHA" in smoke_step["env"]
    assert smoke_step["env"]["STAGING_SMOKE_RETRIES"] == "4"
    assert smoke_step["env"]["STAGING_HEALTH_BASE"] == "${{ vars.PROOFMESH_STAGING_ORIGIN }}"
    assert smoke_step["env"]["EXPECTED_INSTALLER_CHANNEL"] == "dev"
    guard = next(
        step for step in deploy_job["steps"] if step.get("name") == "Validate staging origin"
    )
    assert deploy_job["steps"].index(guard) < deploy_job["steps"].index(ssh_step)


@linux
def test_staging_scripts_bash_syntax_and_dry_run(tmp_path):
    for rel in ("scripts/staging_smoke.sh", "scripts/manual_deploy_staging.sh"):
        script = ROOT / rel
        assert script.is_file()
        assert os.access(script, os.X_OK), f"{rel} should be executable"
        subprocess.run(["bash", "-n", str(script)], check=True)

    archive = tmp_path / "pm-host-release.tar.gz"
    archive.write_bytes(b"placeholder")
    sha = "a" * 40
    res = subprocess.run(
        [
            "bash",
            str(ROOT / "scripts/manual_deploy_staging.sh"),
            "--archive",
            str(archive),
            "--sha",
            sha,
            "--dry-run",
            "--base-url",
            "https://staging.example.invalid",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert f'/usr/local/libexec/proofmesh-host-deploy {sha}' in res.stdout
    assert "-o Compression=no" in res.stdout
    assert f"EXPECTED_SHA={sha}" in res.stdout


@linux
def test_staging_smoke_script_matrix():
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    expected_sha = "0123456789abcdef0123456789abcdef01234567"
    state = {
        "projects": [{"project_id": "demo"}],
        "admin_overview": (401, "application/json", '{"error":"bearer token required"}'),
        "bootstrap_commit": expected_sha,
        "installer_channel": "dev",
        "openapi": (404, "text/plain", "not found"),
        "mcp_www_auth": "Bearer",
    }

    spa_html = (
        '<!doctype html><html lang="zh-CN"><head>'
        '<script type="module" crossorigin src="/assets/index-smoke123.js"></script>'
        '</head><body><div id="root"></div></body></html>'
    )

    class StagingMock(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def _send(self, code, content_type, body, extra_headers=None):
            payload = body.encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            for k, v in (extra_headers or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self):
            if self.path == "/api/runtime":
                self._send(
                    200,
                    "application/json",
                    json.dumps({
                        "api_mode": "headless",
                        "capabilities": ["runtime", "admin-control"],
                        "commit": expected_sha,
                    }),
                )
            elif self.path == "/api/web/bootstrap":
                self._send(
                    200,
                    "application/json",
                    json.dumps({
                        "capabilities": ["runtime", "admin-control"],
                        "commit": state["bootstrap_commit"],
                        "installer_origin": state["installer_origin"],
                        "installer_channel": state["installer_channel"],
                    }),
                )
            elif self.path == "/api/cluster/live?public=1":
                self._send(
                    200,
                    "application/json",
                    json.dumps({"online": {"verifiers": {"online_workers": 1}}, "leaderboards": {}}),
                )
            elif self.path in ("/api/site-notices", "/api/models/tiers"):
                self._send(200, "application/json", "{}")
            elif self.path == "/api/v4/projects":
                self._send(
                    200,
                    "application/json",
                    json.dumps({"items": state["projects"], "next_after": None}),
                )
            elif self.path in ("/api/health", "/api/tasks", "/api/leaderboard"):
                self._send(401, "application/json", '{"error":"bearer token required"}')
            elif self.path == "/api/admin/overview":
                code, ct, body = state["admin_overview"]
                self._send(code, ct, body)
            elif self.path == "/api/unknown-smoke-check":
                self._send(404, "application/json", '{"error":"route_not_taken_over"}')
            elif self.path == "/openapi.json":
                code, ct, body = state["openapi"]
                self._send(code, ct, body)
            elif self.path == "/docs":
                self._send(404, "text/html", "404 Not Found")
            elif self.path in ("/", "/projects"):
                self._send(200, "text/html; charset=utf-8", spa_html)
            elif self.path == "/assets/index-smoke123.js":
                self._send(200, "application/javascript", "console.log('ok');\n")
            elif self.path == "/release.txt":
                self._send(200, "text/plain", "b2f1ddeb917e87a16f56afa85a6fd1964ab6154f\n")
            else:
                self._send(404, "text/plain", "unknown")

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            if length:
                self.rfile.read(length)
            if self.path == "/mcp":
                headers = {"WWW-Authenticate": state["mcp_www_auth"]} if state["mcp_www_auth"] else {}
                self._send(401, "application/json", '{"error":"bearer token required"}', headers)
            else:
                self._send(404, "text/plain", "unknown")

    with HTTPServer(("127.0.0.1", 0), StagingMock) as server:
        origin = f"http://127.0.0.1:{server.server_port}"
        state["installer_origin"] = origin
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def run_smoke(**extra_env):
                env = {
                    **os.environ,
                    "NO_PROXY": "127.0.0.1,localhost",
                    "no_proxy": "127.0.0.1,localhost",
                    "STAGING_HEALTH_BASE": origin,
                    "EXPECTED_SHA": expected_sha,
                    "EXPECTED_INSTALLER_CHANNEL": "dev",
                    "STAGING_SMOKE_RETRIES": "1",
                    "STAGING_SMOKE_RETRY_DELAY": "0",
                    **extra_env,
                }
                return subprocess.run(
                    ["bash", str(ROOT / "scripts/staging_smoke.sh")],
                    capture_output=True,
                    text=True,
                    env=env,
                    check=False,
                )

            ok = run_smoke()
            assert ok.returncode == 0, ok.stdout + ok.stderr
            assert "::warning::" not in ok.stdout

            state["installer_channel"] = "stable"
            assert run_smoke().returncode != 0
            state["installer_channel"] = "dev"
            state["installer_origin"] = "https://wrong.example.invalid"
            assert run_smoke().returncode != 0
            state["installer_origin"] = origin

            # Empty public projects emits warning by default, fails when required.
            state["projects"] = []
            warn_ok = run_smoke()
            assert warn_ok.returncode == 0, warn_ok.stdout + warn_ok.stderr
            assert "::warning::" in warn_ok.stdout
            strict_fail = run_smoke(STAGING_REQUIRE_PUBLIC_PROJECTS="1")
            assert strict_fail.returncode != 0
            state["projects"] = [{"project_id": "demo"}]

            # #1003 guard: /api/admin/overview returning 404 route_not_taken_over must fail.
            state["admin_overview"] = (404, "application/json", '{"error":"route_not_taken_over"}')
            reg_1003 = run_smoke()
            assert reg_1003.returncode != 0
            assert "route_not_taken_over" in reg_1003.stderr
            state["admin_overview"] = (401, "application/json", '{"error":"bearer token required"}')

            # Commit SHA mismatch on /api/web/bootstrap must fail.
            state["bootstrap_commit"] = "f" * 40
            assert run_smoke().returncode != 0
            state["bootstrap_commit"] = expected_sha

            # SPA HTML fallback leak on /openapi.json must fail.
            state["openapi"] = (200, "text/html", spa_html)
            assert run_smoke().returncode != 0
            state["openapi"] = (404, "text/plain", "not found")

            # POST /mcp 401 without WWW-Authenticate header must fail.
            state["mcp_www_auth"] = ""
            assert run_smoke().returncode != 0
        finally:
            server.shutdown()
            thread.join()


@linux
def test_receive_fetch_sends_gzip_and_decompresses_response():
    import gzip
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    seen = []
    payload = b'{"version":"4.0.0"}'

    class GzipHandler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            seen.append(self.headers.get("Accept-Encoding"))
            if "gzip" not in (self.headers.get("Accept-Encoding") or ""):
                self.send_response(429)
                self.end_headers()
                return
            body = gzip.compress(payload)
            self.send_response(200)
            self.send_header("Content-Encoding", "gzip")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), GzipHandler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            assert receive.fetch(f"http://127.0.0.1:{server.server_port}/api/runtime") == payload
            assert seen == ["gzip"]
        finally:
            server.shutdown()
            thread.join()


@linux
def test_staging_deploy_rejects_symlinks_hardlinks_traversal_and_unexpected_paths(tmp_path):
    """BLIND-J5-05: staging receiver rejects symlink chmod escalation & unsafe tar entries."""
    victim = tmp_path / "victim.txt"
    victim.write_text("secret")
    victim.chmod(0o600)

    script_text = (ROOT / "deploy" / "proofmesh-host-deploy.sh").read_text(encoding="utf-8")
    base_dir = tmp_path / "proofmesh"
    server_env = tmp_path / "server.env"
    host_env = tmp_path / "pm-host.env"
    server_env.write_text("DATABASE_URL=unused\n")
    host_env.write_text("")
    for old, new in {
        'BASE_DIR="/opt/proofmesh"': f'BASE_DIR={base_dir.as_posix()!r}',
        'SERVER_ENV="/etc/proofmesh/server.env"': f'SERVER_ENV={server_env.as_posix()!r}',
        'HOST_ENV="/etc/proofmesh/pm-host.env"': f'HOST_ENV={host_env.as_posix()!r}',
    }.items():
        script_text = script_text.replace(old, new)
    deployed_script = tmp_path / "proofmesh-host-deploy.sh"
    _write_deploy_stub(deployed_script, script_text)

    def run_tar(build_fn):
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w:gz") as ar:
            build_fn(ar)
        return subprocess.run(
            [str(deployed_script), "abcdef123456"],
            input=buf.getvalue(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env={**os.environ, "PM_DEPLOY_MIN_FREE_KB": "1"},
            check=False,
        )

    # 1. Symlink inside worker/ attempting chmod escalation on external file.
    def add_symlink(ar):
        info = tarfile.TarInfo("worker/pwn")
        info.type = tarfile.SYMTYPE
        info.linkname = str(victim)
        ar.addfile(info)

    res = run_tar(add_symlink)
    assert res.returncode != 0
    assert b"non-regular entry" in res.stderr
    assert victim.stat().st_mode & 0o777 == 0o600

    # 2. Hardlink entry.
    def add_hardlink(ar):
        info = tarfile.TarInfo("worker/hl")
        info.type = tarfile.LNKTYPE
        info.linkname = "bin/pm-host"
        ar.addfile(info)

    res = run_tar(add_hardlink)
    assert res.returncode != 0
    assert b"non-regular entry" in res.stderr

    # 3. Path traversal entry.
    def add_traversal(ar):
        data = b"oops"
        info = tarfile.TarInfo("../escape")
        info.size = len(data)
        ar.addfile(info, io.BytesIO(data))

    res = run_tar(add_traversal)
    assert res.returncode != 0
    assert b"unsafe path" in res.stderr

    # 4. Unexpected top-level entry outside allowlist.
    def add_unexpected(ar):
        data = b"oops"
        info = tarfile.TarInfo("etc/evil")
        info.size = len(data)
        ar.addfile(info, io.BytesIO(data))

    res = run_tar(add_unexpected)
    assert res.returncode != 0
    assert b"unexpected entry" in res.stderr


@linux
def test_receive_concurrent_advance_same_sha_transition_and_legacy_retention(tmp_path, monkeypatch):
    """C-049: activate refuses concurrent host advance, same-SHA host-releases transition runs preflight, retention reports host-releases."""
    monkeypatch.setattr(receive, "BASE", tmp_path)
    sha_a = "a" * 40
    sha_b = "b" * 40
    releases = tmp_path / "releases"
    legacy_dir = tmp_path / "host-releases"
    backups = tmp_path / "backups"
    releases.mkdir()
    legacy_dir.mkdir()
    backups.mkdir()

    # Legacy host-releases/<sha_a>-ts currently backing `host` symlink.
    legacy_active = legacy_dir / f"{sha_a[:12]}-20261220T000000Z"
    legacy_stale = legacy_dir / f"{sha_b[:12]}-20261219T000000Z"
    legacy_active.mkdir()
    legacy_stale.mkdir()
    (legacy_active / "release.json").write_text(json.dumps({"engine": sha_a}))
    (legacy_stale / "release.json").write_text(json.dumps({"engine": sha_b}))
    (tmp_path / "host").symlink_to(legacy_active)
    (tmp_path / "assets").symlink_to(legacy_active)

    # Retention report surfaces unprotected legacy host-releases only.
    report = receive.retention_report()
    assert report["review_legacy_host_releases"] == [legacy_stale.name]

    # activate() refuses if live host advanced concurrently past expected_current.
    target_b = releases / sha_b
    target_b.mkdir()
    (target_b / "release.json").write_text(json.dumps({"engine": sha_b}))
    with pytest.raises(RuntimeError, match="advanced concurrently"):
        receive.activate("host", target_b, expected_current="c" * 40)

    # Same-SHA transition from host-releases/ -> releases/<sha_a> still runs preflight & activates.
    preflight_calls = []
    activated = []
    monkeypatch.setattr(receive, "unpack", unpack_host_receipt)
    monkeypatch.setattr(receive, "check_release", lambda _stage, _sha: None)
    monkeypatch.setattr(receive, "check_smoke_identity", lambda: None)
    monkeypatch.setattr(receive, "preflight", lambda stage: preflight_calls.append(stage.name))
    monkeypatch.setattr(receive, "require_space", lambda *_a: None)
    monkeypatch.setattr(
        receive,
        "activate",
        lambda comp, target, expected_current=None: activated.append((comp, target, expected_current)),
    )
    receive.receive(f"host {sha_a} {sha_a}", io.BytesIO())
    assert preflight_calls == [sha_a]
    assert activated == [("host", releases / sha_a, sha_a)]


@linux
def test_retired_prod_host_deploy_stub_fails_closed_and_forwards_receive_commands(tmp_path):
    """DEC-14 Option A: legacy bare-SHA fails closed (exit 2); valid receive.py commands forward cleanly."""
    script = ROOT / "deploy" / "proofmesh-prod-host-deploy.sh"
    fake_receive = tmp_path / "fake-receive"
    _write_deploy_stub(fake_receive, '#!/bin/sh\nprintf "FORWARDED:%s\\n" "$SSH_ORIGINAL_COMMAND"\n')

    # Legacy bare-SHA fails closed with exit 2.
    legacy = subprocess.run(
        ["bash", str(script), "a" * 40],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "PM_PRODUCTION_RECEIVE_BIN": str(fake_receive)},
        check=False,
    )
    assert legacy.returncode == 2
    assert b"Retired deploy receiver" in legacy.stderr

    # Valid receive.py protocol commands forward cleanly to canonical receiver.
    for cmd in ("status", f"origin-v1 {FIXTURE_PRODUCTION_ORIGIN}", f"host {'a' * 40} {'b' * 40}", f"assets {'b' * 40} {'b' * 40}"):
        ok = subprocess.run(
            ["bash", str(script)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env={
                **os.environ,
                "SSH_ORIGINAL_COMMAND": cmd,
                "PM_PRODUCTION_RECEIVE_BIN": str(fake_receive),
            },
            check=False,
        )
        assert ok.returncode == 0, ok.stderr.decode()
        assert ok.stdout.decode().strip() == f"FORWARDED:{cmd}"


_PROXY_OK = "LoadState=loaded\nId=caddy.service\nActiveState=active\nCanReload=yes\n"


@linux
@pytest.mark.parametrize("field", ["version", "commit"])
def test_proxy_reload_rechecks_stale_identity_once_before_business_gates(monkeypatch, field):
    sleeps, cluster = [], []
    healthy = {"version": "4.5.1", "commit": "b" * 40, "github_login": True}
    expected = {"version": healthy["version"], "engine": healthy["commit"]}
    replies = iter([{**healthy, field: "stale"}] * 2 + [healthy])
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)
    monkeypatch.setattr(receive, "fetch", lambda url, **kw: json.dumps(next(replies)).encode())
    monkeypatch.setattr(receive, "check_cluster", cluster.append)
    receive._retry_verify(
        lambda: receive._verify_runtime_origin(receive.PUBLIC, expected), attempts=2, after_reload=True
    )
    assert sleeps == [0.05, 2]
    assert cluster == [receive.PUBLIC]


@linux
@pytest.mark.parametrize("after_reload,first", [(False, "identity"), (True, "network"), (True, "business")])
def test_proxy_fast_probe_excludes_other_failures_and_late_mismatches(monkeypatch, after_reload, first):
    sleeps = []
    stale = receive._RuntimeMismatch("wrong runtime commit")
    failures = iter([{"identity": stale, "network": OSError(), "business": RuntimeError()}[first], stale])
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)

    def fail():
        raise next(failures)

    with pytest.raises(receive._RuntimeMismatch):
        receive._retry_verify(fail, attempts=2, after_reload=after_reload)
    assert sleeps == [2]


@linux
@pytest.mark.parametrize("same_release", [False, True])
def test_proxy_cutover_rejects_inconsistent_live_link(tmp_path, monkeypatch, same_release):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    link = tmp_path / "host-blue"
    link.unlink()
    link.symlink_to(dirs["history"])
    monkeypatch.setattr(subprocess, "run", lambda *_a, **_k: pytest.fail("unexpected mutation"))
    with pytest.raises(RuntimeError, match="host-blue does not match host"):
        receive.activate("host", dirs["old" if same_release else "new"], expected_current=dirs["old"].name)
    assert not (tmp_path / "host-green").exists()


def _proxy_setting(tmp_path, monkeypatch, value, uid=0):
    path = tmp_path / receive.HOST_PROXY_FILE
    path.write_bytes(value)
    path.chmod(0o644)
    # Simulate a root-installed setting even on an unprivileged CI runner.
    original, setting = os.fstat, path.stat()

    def fstat(fd):
        info = original(fd)
        if not os.path.samestat(info, setting):
            return info
        fields = list(info)
        fields[stat.ST_UID] = uid
        return os.stat_result(fields)

    monkeypatch.setattr(os, "fstat", fstat)
    return path


@linux
@pytest.mark.parametrize("case", [
    "other-unit", "two-lines", "oversize", "symlink", "fifo", "wrong-owner", "writable",
])
def test_host_proxy_rejects_unsafe_setting(tmp_path, monkeypatch, case):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    value = {
        "other-unit": b"other.service\n",
        "two-lines": b"caddy.service\nproofmesh-proxy.service\n",
        "oversize": b"caddy.service\n" + b" " * 4096,
    }.get(case, b"proofmesh-proxy.service\n")
    path = _proxy_setting(tmp_path, monkeypatch, value, uid=123 if case == "wrong-owner" else 0)
    if case == "symlink":
        path.symlink_to(path.rename(tmp_path / "other"))
    elif case == "fifo":
        path.unlink()
        os.mkfifo(path)
    elif case == "writable":
        path.chmod(0o664)
    monkeypatch.setattr(subprocess, "check_output", lambda *_a, **_k: pytest.fail("unsafe selection"))
    with pytest.raises(RuntimeError, match="host-proxy-service"):
        receive._check_host_proxy()


@linux
@pytest.mark.parametrize("case", ["alias", "not-found", "inactive", "unsupported", "missing", "timeout"])
def test_host_proxy_check_precedes_standby_mutation(tmp_path, monkeypatch, case):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    before = _activation_links(tmp_path)

    def show(cmd, **kw):
        assert cmd == ["systemctl", "show", "caddy.service", "--property=Id,LoadState,ActiveState,CanReload"]
        assert kw["timeout"] == 10
        if case == "timeout":
            raise subprocess.TimeoutExpired(cmd, 10)
        return {
            "alias": _PROXY_OK.replace("caddy.service", "other.service"),
            "not-found": _PROXY_OK.replace("loaded", "not-found"),
            "inactive": _PROXY_OK.replace("=active", "=inactive"),
            "unsupported": _PROXY_OK.replace("=yes", "=no"),
            "missing": _PROXY_OK.replace("CanReload=yes\n", ""),
        }[case]

    monkeypatch.setattr(subprocess, "check_output", show)
    monkeypatch.setattr(subprocess, "run", lambda *_a, **_k: pytest.fail("unexpected mutation"))
    monkeypatch.setattr(receive, "switch", lambda *_a: pytest.fail("unexpected link change"))
    with pytest.raises(RuntimeError, match="caddy.service"):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)
    assert _activation_links(tmp_path) == before
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "blue\n"
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == receive._upstream_snippet("blue")


@linux
def test_host_proxy_check_is_local_and_read_only(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    monkeypatch.setattr(sys, "argv", ["receive.py", "--check-host-proxy"])
    monkeypatch.delenv("SSH_ORIGINAL_COMMAND", raising=False)
    monkeypatch.setattr(subprocess, "check_output", lambda *_a, **_k: _PROXY_OK)
    receive.main()
    assert capsys.readouterr().out == "caddy.service: active, reload supported\n"
    assert list(tmp_path.iterdir()) == []
    monkeypatch.setattr(subprocess, "check_output", lambda *_a, **_k: _PROXY_OK.replace("=yes", "=no"))
    with pytest.raises(SystemExit, match="CanReload=yes"):
        receive.main()
    assert list(tmp_path.iterdir()) == []
    monkeypatch.setenv("SSH_ORIGINAL_COMMAND", "status")
    forwarded = []
    monkeypatch.setattr(receive, "receive", lambda cmd, _stream: forwarded.append(cmd))
    receive.main()
    assert forwarded == ["status"]


def _setup_blue_green(tmp_path, monkeypatch, active_slot="blue"):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    monkeypatch.setattr(receive, "_consumer_endpoint", lambda unit, key: None)
    monkeypatch.setattr(receive.time, "sleep", lambda _delay: None)
    monkeypatch.setattr(subprocess, "check_output", lambda *_a, **_k: _PROXY_OK)
    releases = tmp_path / "releases"
    releases.mkdir()
    dirs = {}
    for label, ch in (("history", "1"), ("old", "a"), ("new", "b"), ("next", "c")):
        sha = ch * 40
        d = releases / sha
        (d / "bin").mkdir(parents=True)
        (d / "bin/pm-host").write_bytes(f"bin-{label}".encode())
        (d / "release.json").write_text(json.dumps({"engine": sha, "version": f"4.4.{label}"}))
        dirs[label] = d
    (tmp_path / "host").symlink_to(dirs["old"])
    (tmp_path / "host-previous").symlink_to(dirs["history"])
    (tmp_path / "assets").symlink_to(dirs["old"])
    (tmp_path / f"host-{active_slot}").symlink_to(dirs["old"])
    (tmp_path / receive.HOST_SLOT_FILE).write_text(f"{active_slot}\n", encoding="utf-8")
    (tmp_path / receive.HOST_UPSTREAM_FILE).write_text(
        receive._upstream_snippet(active_slot), encoding="utf-8"
    )
    return dirs


def _setup_marker_proxy(tmp_path, monkeypatch, *, owner=0):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    (tmp_path / receive.HOST_UPSTREAM_FILE).write_text("import host-markers.caddy\n")
    template = ROOT / "deploy/production" / receive.HOST_MARKERS_FILE
    (tmp_path / template.name).write_bytes(template.read_bytes())
    (tmp_path / "host-route-blue").touch()
    # Simulate root-installed files in unprivileged CI, preserving mode and link counts.
    lstat = Path.lstat

    def owned(path):
        info = lstat(path)
        if path != tmp_path and path.parent != tmp_path:
            return info
        fields = list(info)
        fields[stat.ST_UID] = owner if path.name.startswith("host-route-") else 0
        return os.stat_result(fields)

    monkeypatch.setattr(Path, "lstat", owned)
    monkeypatch.setattr(subprocess, "check_output", lambda *_a, **_kw: _PROXY_OK.replace("=yes", "=no"))
    return dirs


@linux
@pytest.mark.parametrize("case", [
    "missing", "duplicate", "stale", "wrong-owner", "writable", "nonempty", "hardlink",
    "symlink", "directory", "missing-slot", "missing-both", "legacy", "writable-config", "unsafe-root",
])
def test_marker_preflight_rejects_ambiguous_or_unsafe_routing(tmp_path, monkeypatch, case):
    dirs = _setup_marker_proxy(tmp_path, monkeypatch, owner=123 if case == "wrong-owner" else 0)
    blue = tmp_path / "host-route-blue"
    green = tmp_path / "host-route-green"
    if case == "missing":
        blue.unlink()
    elif case == "duplicate":
        green.touch()
    elif case == "stale":
        blue.rename(green)
    elif case == "writable":
        blue.chmod(0o664)
    elif case == "nonempty":
        blue.write_bytes(b"x")
    elif case == "hardlink":
        (tmp_path / "alias").hardlink_to(blue)
    elif case == "symlink":
        blue.symlink_to(blue.rename(tmp_path / "other"))
    elif case == "directory":
        blue.unlink()
        blue.mkdir()
    elif case in ("missing-slot", "missing-both"):
        (tmp_path / receive.HOST_SLOT_FILE).unlink()
        if case == "missing-both":
            blue.unlink()
    elif case == "legacy":
        (tmp_path / receive.HOST_UPSTREAM_FILE).write_text(receive._upstream_snippet("blue"))
    elif case == "writable-config":
        (tmp_path / receive.HOST_MARKERS_FILE).chmod(0o666)
    elif case == "unsafe-root":
        tmp_path.chmod(0o775)
    monkeypatch.setattr(subprocess, "run", lambda *_a, **_k: pytest.fail("unexpected mutation"))
    monkeypatch.setattr(receive, "urlopen", lambda *_a, **_k: pytest.fail("unexpected request"))
    monkeypatch.setattr(receive.http.client, "HTTPSConnection", lambda *_a, **_k: pytest.fail("unexpected probe"))
    with pytest.raises(RuntimeError, match="Host route|inconsistent blue/green"):
        receive.activate("host", dirs["new"])
    assert not (tmp_path / "host-green").exists()


@linux
@pytest.mark.parametrize("case", ["missing", "duplicate", "stale", "wrong_commit", "redirect", "oversize", "ok"])
def test_public_marker_requires_fresh_matched_route_and_runtime(tmp_path, monkeypatch, case, capsys):
    from email.message import Message

    dirs = _setup_marker_proxy(tmp_path, monkeypatch)
    monkeypatch.delenv("SSH_ORIGINAL_COMMAND", raising=False)
    monkeypatch.setattr(sys, "argv", ["receive.py", "--check-host-proxy"])
    monkeypatch.setattr(subprocess, "run", lambda *_a, **_k: pytest.fail("unexpected mutation"))
    probes = []

    class Client:
        def __init__(self, host, *, timeout):
            assert timeout == 5 and receive.PUBLIC == f"https://{host}"

        def request(self, method, path, *, headers):
            assert headers == {"Cache-Control": "no-cache"} and method == "GET"
            assert path.startswith("/api/runtime?pm_route_probe=") and path not in probes
            probes.append(path)

        def getresponse(self):
            body = {"version": "4.4.old", "commit": dirs["new" if case == "wrong_commit" else "old"].name}
            response = io.BytesIO(json.dumps(body).encode() + (b" " * 65536 if case == "oversize" else b""))
            response.status = 302 if case == "redirect" else 200
            response.headers = Message()
            if case != "missing":
                response.headers[receive.HOST_ROUTE_HEADER] = "green" if case == "stale" else "blue"
            if case == "duplicate":
                response.headers[receive.HOST_ROUTE_HEADER] = "blue"
            return response

        def close(self):
            pass

    monkeypatch.setattr(receive.http.client, "HTTPSConnection", Client)
    if case == "ok":
        receive.main()
        receive.main()
        assert len(probes) == 2
        assert "marker routing to blue" in capsys.readouterr().out
    else:
        with pytest.raises(SystemExit, match="public"):
            receive.main()


@linux
@pytest.mark.parametrize("case", [
    "success", "candidate-rejected", "after-rename", "unconfirmed", "old-proxy", "stale-loopback",
    "stale-after-wait", "rollback-stale-after-wait",
])
def test_marker_cutover_and_rollback_without_proxy_reload(tmp_path, monkeypatch, case):
    dirs = _setup_marker_proxy(tmp_path, monkeypatch)
    upstream = tmp_path / receive.HOST_UPSTREAM_FILE
    initial = upstream.stat()
    (tmp_path / receive.HOST_LOCAL_FILE).touch()
    events = []

    def run(cmd, **_kw):
        assert cmd[0] == "systemctl" and cmd[1] != "reload"
        events.append((cmd[1], cmd[-1]))
        return subprocess.CompletedProcess(cmd, 0)

    def route(target, slot, loopback):
        assert loopback and slot == receive._marker_slot()
        assert target == dirs["old" if slot == "blue" else "new"]
        if case == "old-proxy" or (case == "stale-loopback" and slot == "green"):
            raise RuntimeError("unconfirmed route")
        if case == "stale-after-wait" and slot == "green" and ("route", "green") in events:
            raise RuntimeError("unconfirmed route")
        if (slot == "blue" and ((case == "unconfirmed" and events)
                or (case == "rollback-stale-after-wait" and events.count(("route", "blue")) == 2))):
            raise RuntimeError("rollback not confirmed")
        events.append(("route", slot))

    def public(target):
        assert receive._marker_slot() == "green" and target == dirs["new"]
        if case in ("candidate-rejected", "unconfirmed", "rollback-stale-after-wait"):
            raise RuntimeError("public failure")

    move = receive._move_host_marker

    def rename(source, dest):
        move(source, dest)
        if dest == "green" and case == "after-rename":
            raise OSError("uncertain rename")

    monkeypatch.setattr(receive, "_move_host_marker", rename)
    monkeypatch.setattr(receive, "_verify_host_route", route)
    monkeypatch.setattr(receive, "verify_host_slot", lambda *_a: None)
    monkeypatch.setattr(receive, "verify_host_public", public)
    monkeypatch.setattr(receive, "verify_host_public_runtime", lambda target, *, rollback_id: None)
    monkeypatch.setattr(subprocess, "run", run)
    pending = tmp_path / receive.ROLLBACK_PENDING
    if case == "success":
        receive.activate("host", dirs["new"])
        assert receive._marker_slot() == receive._active_host_slot() == "green"
        assert events.index(("route", "green")) < events.index(("disable", "pm-host@blue.service"))
        assert events[-1] == ("stop", "pm-host@blue.service")
    else:
        with pytest.raises((RuntimeError, OSError), match="unconfirmed route|public failure|uncertain rename"):
            receive.activate("host", dirs["new"])
        assert receive._marker_slot() == "blue"
        if case == "old-proxy":
            assert not events
        elif case in ("unconfirmed", "rollback-stale-after-wait"):
            assert pending.exists()
            assert (tmp_path / "host-green").resolve() == dirs["new"]
            assert not any(action in ("disable", "stop") for action, _ in events)
            with pytest.raises(RuntimeError, match=receive.ROLLBACK_PENDING):
                receive.activate("host", dirs["next"])
        else:
            assert receive._active_host_slot() == "blue" and (tmp_path / "host").resolve() == dirs["old"]
            assert events.count(("route", "blue")) == 3
            assert events[-1] == ("stop", "pm-host@green.service")
    assert os.path.samestat(initial, upstream.stat())
    assert pending.exists() == (case in ("unconfirmed", "rollback-stale-after-wait"))


@linux
@pytest.mark.parametrize("elapsed, delay", [(0, 3), (1.75, 1.25), (3, 0), (7, 0)])
def test_marker_drain_counts_prior_checks_and_rechecks_after_wait(monkeypatch, elapsed, delay):
    events = []
    monkeypatch.setattr(receive.time, "monotonic", lambda: 100 + elapsed)
    monkeypatch.setattr(receive.time, "sleep", lambda seconds: events.append(("wait", seconds)))
    monkeypatch.setattr(receive, "_check_host_consumers", lambda: True)
    monkeypatch.setattr(receive, "_verify_host_route", lambda *probe: events.append(probe))
    receive._confirm_before_marker_drain("new", "green", False, 100)
    expected = [("new", "green", False)]
    if delay:
        expected.extend([("wait", delay), ("new", "green", True)])
    assert events == expected


@linux
@pytest.mark.parametrize("drift", [False, True])
def test_marker_retry_repairs_boot_units_only_after_rechecking_the_live_route(tmp_path, monkeypatch, drift):
    dirs = _setup_marker_proxy(tmp_path, monkeypatch)
    probes, commands = [], []

    def verified(target, slot, loopback):
        assert slot == "blue" and target == dirs["old"] and not loopback
        probes.append(slot)

    def verify(_component, _target):
        if drift:
            (tmp_path / "host-route-blue").rename(tmp_path / "host-route-green")

    def run(cmd, **_kw):
        assert probes == ["blue", "blue"]
        commands.append(tuple(cmd[1:]))
        if cmd[1] == "is-enabled" and cmd[2] == "pm-host@blue.service":
            return subprocess.CompletedProcess(cmd, 1, stdout="disabled\n")
        return subprocess.CompletedProcess(cmd, 0, stdout="enabled\n")

    monkeypatch.setattr(receive, "_verify_host_route", verified)
    monkeypatch.setattr(receive, "verify", verify)
    monkeypatch.setattr(subprocess, "run", run)
    if drift:
        with pytest.raises(RuntimeError, match="committed slot"):
            receive.activate("host", dirs["old"])
        assert not commands
    else:
        receive.activate("host", dirs["old"])
        assert commands == [
            ("is-enabled", "pm-host@blue.service"), ("is-enabled", "pm-host@green.service"),
            ("enable", "pm-host@blue.service"), ("disable", "pm-host@green.service"),
        ]


@linux
def test_blue_green_host_cutover_alternates_slots_and_boot_units_zero_downtime(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="blue")
    events = []
    enabled_units = {"pm-host@blue.service"}

    original_write_file_atomic = receive._write_file_atomic

    def write_file_atomic(path, content, **kwargs):
        events.append(("write", path.name))
        return original_write_file_atomic(path, content, **kwargs)

    def run(cmd, check=False, **_kw):
        assert cmd[0] == "systemctl"
        events.append((cmd[1], cmd[2]))
        if cmd[1] == "is-enabled":
            if cmd[2] in enabled_units:
                return subprocess.CompletedProcess(cmd, 0, stdout="enabled\n")
            return subprocess.CompletedProcess(cmd, 1, stdout="disabled\n")
        if cmd[1] == "enable":
            enabled_units.add(cmd[2])
        elif cmd[1] == "disable":
            enabled_units.discard(cmd[2])
        return subprocess.CompletedProcess(cmd, 0)

    def check_catalog_lock(*, frozen):
        fd = os.open(tmp_path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            if frozen:
                with pytest.raises(BlockingIOError):
                    fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
            else:
                fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        finally:
            os.close(fd)

    def verify_slot(target, slot):
        check_catalog_lock(frozen=True)
        events.append(("verify_slot", slot, target.name))
        assert (tmp_path / f"host-{slot}").resolve() == target
        active = (tmp_path / receive.HOST_SLOT_FILE).read_text().strip()
        if slot != active:
            # Upstream must not have flipped to the candidate before loopback passes.
            assert receive.HOST_SLOTS[slot] not in (tmp_path / receive.HOST_UPSTREAM_FILE).read_text()

    def verify_public(target):
        check_catalog_lock(frozen=True)
        active = (tmp_path / receive.HOST_SLOT_FILE).read_text().strip()
        events.append(("verify_public", active, target.name))
        assert (tmp_path / "host").resolve() == target
        assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == receive._upstream_snippet(active)

    def assert_reboot_matches_committed_slot(expected_slot, expected_dir):
        check_catalog_lock(frozen=False)
        assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == f"{expected_slot}\n"
        assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == receive._upstream_snippet(expected_slot)
        assert enabled_units == {f"pm-host@{expected_slot}.service"}
        assert (tmp_path / f"host-{expected_slot}").resolve() == expected_dir

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "_write_file_atomic", write_file_atomic)
    monkeypatch.setattr(receive, "verify_host_slot", verify_slot)
    monkeypatch.setattr(receive, "verify_host_public", verify_public)

    # First cutover: blue (old) -> green (new). Reboot starts green matching 127.0.0.1:8789.
    receive.activate("host", dirs["new"], expected_current=dirs["old"].name)
    assert events == [
        ("restart", "pm-host@green.service"),
        ("verify_slot", "green", dirs["new"].name),
        ("enable", "pm-host@green.service"),
        ("write", "host-upstream.caddy"),
        ("reload", "caddy.service"),
        ("write", "host-slot"),
        ("verify_public", "green", dirs["new"].name),
        ("disable", "pm-host@blue.service"),
        ("stop", "pm-host@blue.service"),
    ]
    assert_reboot_matches_committed_slot("green", dirs["new"])
    assert (tmp_path / "host").resolve() == dirs["new"]
    assert (tmp_path / "host-previous").resolve() == dirs["old"]

    # Same-release retry verifies in place without restarting or reloading Caddy.
    events.clear()
    receive.activate("host", dirs["new"], expected_current=dirs["new"].name)
    retry_checks = [
        ("verify_slot", "green", dirs["new"].name),
        ("verify_public", "green", dirs["new"].name),
        ("is-enabled", "pm-host@green.service"),
        ("is-enabled", "pm-host@blue.service"),
    ]
    assert events == retry_checks
    assert_reboot_matches_committed_slot("green", dirs["new"])

    # Interruption after the links moved but before enable, or before disable.
    for green_enabled in (False, True):
        enabled_units.add("pm-host@blue.service")
        if not green_enabled:
            enabled_units.discard("pm-host@green.service")
        events.clear()
        receive.activate("host", dirs["new"], expected_current=dirs["new"].name)
        repair = [] if green_enabled else [("enable", "pm-host@green.service")]
        assert events == retry_checks + repair + [("disable", "pm-host@blue.service")]
        assert_reboot_matches_committed_slot("green", dirs["new"])
        assert (tmp_path / "host-previous").resolve() == dirs["old"]

    # Second cutover: green (new) -> blue (next). Reboot starts blue matching 127.0.0.1:8788.
    events.clear()
    receive.activate("host", dirs["next"], expected_current=dirs["new"].name)
    assert events == [
        ("restart", "pm-host@blue.service"),
        ("verify_slot", "blue", dirs["next"].name),
        ("enable", "pm-host@blue.service"),
        ("write", "host-upstream.caddy"),
        ("reload", "caddy.service"),
        ("write", "host-slot"),
        ("verify_public", "blue", dirs["next"].name),
        ("disable", "pm-host@green.service"),
        ("stop", "pm-host@green.service"),
    ]
    assert_reboot_matches_committed_slot("blue", dirs["next"])
    assert (tmp_path / "host").resolve() == dirs["next"]
    assert (tmp_path / "host-previous").resolve() == dirs["new"]


@linux
def test_blue_green_retry_refuses_uncertain_boot_or_upstream(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    monkeypatch.setattr(receive, "verify", lambda *_: None)
    seed = Path(receive.__file__).with_name(receive.HOST_UPSTREAM_FILE)
    (tmp_path / receive.HOST_UPSTREAM_FILE).write_bytes(seed.read_bytes())
    commands = []

    def run(cmd, **_kwargs):
        commands.append(cmd)
        return subprocess.CompletedProcess(cmd, 1, stdout="masked\n")

    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(RuntimeError, match="unexpected boot state"):
        receive.activate("host", dirs["old"], expected_current=dirs["old"].name)
    assert commands == [["systemctl", "is-enabled", "pm-host@blue.service"]]
    commands.clear()
    (tmp_path / receive.HOST_UPSTREAM_FILE).write_text(receive._upstream_snippet("green"))
    with pytest.raises(RuntimeError, match=r"host-upstream\.caddy does not match"):
        receive.activate("host", dirs["old"], expected_current=dirs["old"].name)
    assert not commands


@linux
@pytest.mark.parametrize(
    "invalid, error", [("host-previous", FileExistsError), ("host-upstream.caddy", RuntimeError)]
)
def test_blue_green_snapshot_failure_leaves_standby_untouched(tmp_path, monkeypatch, invalid, error):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    (tmp_path / "host-green").symlink_to(dirs["history"])
    path = tmp_path / invalid
    if invalid == "host-previous":
        path.unlink()
        path.write_text("not a link")
    else:
        config = tmp_path / "upstream.caddy"
        path.rename(config)
        path.symlink_to(config)
    links = _activation_links(tmp_path)
    events = []

    def run(cmd, **_kw):
        events.append(tuple(cmd[1:]))
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify_host_slot", lambda _, slot: events.append(("loopback", slot)))
    monkeypatch.setattr(receive, "verify_host_public", lambda _: pytest.fail("unexpected public check"))
    with pytest.raises(error, match=invalid):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    assert events == []
    assert _activation_links(tmp_path) == links
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "blue\n"
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == receive._upstream_snippet("blue")


@linux
def test_blue_green_retry_checks_standby_before_enabling_active(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    monkeypatch.setattr(receive, "verify", lambda *_: None)
    commands = []

    def run(cmd, **_kwargs):
        commands.append(cmd)
        state = "disabled" if cmd[2] == "pm-host@blue.service" else "masked"
        return subprocess.CompletedProcess(cmd, 1, stdout=state + "\n")

    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(RuntimeError, match="unexpected boot state"):
        receive.activate("host", dirs["old"], expected_current=dirs["old"].name)
    assert commands == [
        ["systemctl", "is-enabled", "pm-host@blue.service"],
        ["systemctl", "is-enabled", "pm-host@green.service"],
    ]


@linux
@pytest.mark.parametrize(
    "change, error", [("wrong-slot", "host upstream does not match"), ("symlink", "got symlink")]
)
def test_blue_green_retry_rechecks_upstream_after_verification(tmp_path, monkeypatch, change, error):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    upstream = tmp_path / receive.HOST_UPSTREAM_FILE

    def verify(*_):
        if change == "symlink":
            config = upstream.rename(tmp_path / "upstream.caddy")
            upstream.symlink_to(config)
        else:
            upstream.write_text(receive._upstream_snippet("green"), encoding="utf-8")

    monkeypatch.setattr(receive, "verify", verify)
    monkeypatch.setattr(subprocess, "run", lambda *_a, **_kw: pytest.fail("unexpected systemctl"))
    with pytest.raises(RuntimeError, match=error):
        receive.activate("host", dirs["old"], expected_current=dirs["old"].name)


@linux
def test_standby_repeated_zero_mainpid_stops_only_candidate_before_cutover(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    events, sleeps = [], []
    original = subprocess.check_output

    def output(cmd, **kwargs):
        if cmd[2] == "pm-host@green.service":
            assert cmd[3:] == ["-p", "MainPID", "--value"]
            events.append(("pid", cmd[2]))
            return "0\n"
        return original(cmd, **kwargs)

    def run(cmd, **kwargs):
        events.append((cmd[1], cmd[2]))
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(subprocess, "check_output", output)
    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)
    with pytest.raises(RuntimeError, match="pm-host@green.service is not running"):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    assert sleeps == [1]
    assert events == [(action, "pm-host@green.service") for action in ("restart", "pid", "pid", "stop")]
    assert (tmp_path / "host").resolve() == dirs["old"]
    assert (tmp_path / "host-previous").resolve() == dirs["history"]
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "blue\n"
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == receive._upstream_snippet("blue")
    assert not (tmp_path / "host-green").is_symlink()


@linux
@pytest.mark.parametrize("starting", [True, False])
def test_fast_loopback_probes_do_not_spend_normal_cold_start_retries(monkeypatch, starting):
    sleeps = []
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)
    early = [0.1, 0.25, 0.5] if starting else []
    expected = early + [2] * 9

    def boot():
        if len(sleeps) < len(expected):
            raise ConnectionRefusedError

    receive._retry_verify(boot, starting_slot=starting)
    assert sleeps == expected


@linux
@pytest.mark.parametrize("starting", [True, False])
def test_host_waits_for_exec_before_runtime_probe(tmp_path, monkeypatch, starting):
    exe = tmp_path / "bin/pm-host"
    exe.parent.mkdir()
    exe.touch()
    (tmp_path / "release.json").write_text("{}")
    sleeps, probes = [], []
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: str(os.getpid()))
    monkeypatch.setattr(receive, "_verify_runtime_origin", lambda *a: probes.append(a))

    def after_delay(delay):
        assert not probes
        sleeps.append(delay)
        exe.unlink()
        exe.symlink_to(sys.executable)

    monkeypatch.setattr(receive.time, "sleep", after_delay)
    receive._retry_verify(lambda: receive.verify_host_slot(tmp_path, "green"), starting_slot=starting)
    assert sleeps == ([0.1] if starting else [2])
    assert probes == [(receive._host_origin("green"), {})]


@linux
def test_persistent_wrong_standby_binary_never_reaches_runtime(tmp_path, monkeypatch):
    exe = tmp_path / "bin/pm-host"
    exe.parent.mkdir()
    exe.touch()
    sleeps = []
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: str(os.getpid()))
    monkeypatch.setattr(receive, "_verify_runtime_origin", lambda *a: pytest.fail("unexpected runtime probe"))
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)

    with pytest.raises(RuntimeError, match="not running the selected binary"):
        receive._retry_verify(lambda: receive.verify_host_slot(tmp_path, "green"), attempts=2, starting_slot=True)
    assert sleeps == [0.1, 0.25, 0.5, 2]


@linux
def test_one_zero_pid_or_intermittent_failures_keep_probing(monkeypatch):
    sleeps = []
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)
    missing = receive._HostProcessMissing("candidate restarting")
    outcomes = iter((missing, ConnectionRefusedError(), missing, RuntimeError(), missing, None))

    def verify():
        result = next(outcomes)
        if result:
            raise result

    receive._retry_verify(verify, starting_slot=True)
    assert sleeps == [1, 0.1, 1, 2, 1]


@linux
def test_repeated_zero_pid_does_not_shorten_active_or_rollback_checks(monkeypatch):
    sleeps = []
    monkeypatch.setattr(receive.time, "sleep", sleeps.append)

    def missing():
        raise receive._HostProcessMissing("active restarting")

    with pytest.raises(RuntimeError, match="active restarting"):
        receive._retry_verify(missing, attempts=3, after_reload=True)
    assert sleeps == [2, 2]


@linux
def test_blue_green_standby_loopback_failure_never_touches_live_traffic(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="blue")
    events = []

    def run(cmd, check=False, **_kw):
        events.append((cmd[1], cmd[2]))
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(
        receive, "verify_host_slot", lambda *_a: (_ for _ in ()).throw(RuntimeError("boot failed"))
    )
    monkeypatch.setattr(
        receive, "verify_host_public", lambda *_a: pytest.fail("public verify must not run")
    )

    with pytest.raises(RuntimeError, match="boot failed"):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    assert events == [
        ("restart", "pm-host@green.service"),
        ("stop", "pm-host@green.service"),
    ]
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "blue\n"
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == "reverse_proxy 127.0.0.1:8788\n"
    assert (tmp_path / "host").resolve() == dirs["old"]
    assert (tmp_path / "host-previous").resolve() == dirs["history"]
    assert not (tmp_path / "host-green").exists()


@linux
def test_blue_green_interrupted_cutover_state_is_rejected_before_restart(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="blue")
    events = []

    def run(cmd, check=False, **_kw):
        events.append(tuple(cmd[1:]))
        return subprocess.CompletedProcess(cmd, 0)

    (tmp_path / receive.HOST_UPSTREAM_FILE).write_text(
        receive._upstream_snippet("green"), encoding="utf-8"
    )
    monkeypatch.setattr(subprocess, "run", run)

    with pytest.raises(RuntimeError, match=r"host-upstream\.caddy.*host-slot=blue"):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    assert events == []
    assert (tmp_path / "host").resolve() == dirs["old"]
    assert not (tmp_path / "host-green").exists()

    for upstream in (
        receive._upstream_snippet("blue") + receive._upstream_snippet("green"),
        receive._upstream_snippet("blue") + "header /extra",
    ):
        (tmp_path / receive.HOST_UPSTREAM_FILE).write_text(upstream, encoding="utf-8")
        with pytest.raises(RuntimeError, match="inconsistent blue/green state"):
            receive._check_host_upstream_consistency(
                "blue", tmp_path / receive.HOST_UPSTREAM_FILE
            )


@linux
def test_blue_green_first_cutover_accepts_seed_upstream_comments(tmp_path, monkeypatch):
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="blue")
    seed = ROOT / "deploy/production/host-upstream.caddy"
    (tmp_path / receive.HOST_UPSTREAM_FILE).write_bytes(seed.read_bytes())
    events = []
    enabled_units = {"pm-host@blue.service"}

    def run(cmd, check=False, **_kw):
        events.append(tuple(cmd[1:]))
        if cmd[1] == "enable":
            enabled_units.add(cmd[2])
        elif cmd[1] == "disable":
            enabled_units.discard(cmd[2])
        return subprocess.CompletedProcess(cmd, 0)

    def verify_slot(target, slot):
        events.append(("verify_slot", slot, target.name))

    def verify_public(target):
        events.append(("verify_public", target.name))

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify_host_slot", verify_slot)
    monkeypatch.setattr(receive, "verify_host_public", verify_public)

    receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    assert enabled_units == {"pm-host@green.service"}
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "green\n"
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == receive._upstream_snippet("green")
    assert (tmp_path / "host").resolve() == dirs["new"]
    assert events == [
        ("restart", "pm-host@green.service"),
        ("verify_slot", "green", dirs["new"].name),
        ("enable", "pm-host@green.service"),
        ("reload", "caddy.service"),
        ("verify_public", dirs["new"].name),
        ("disable", "pm-host@blue.service"),
        ("stop", "pm-host@blue.service"),
    ]


@linux
@pytest.mark.parametrize("proxy_unit", ["caddy.service", "proofmesh-proxy.service"])
@pytest.mark.parametrize("failure_mode", ["reload", "public", "mcp_timeout", "disable_old_boot"])
def test_blue_green_post_cutover_failure_verifies_old_and_traffic_before_stopping_standby(
    tmp_path, monkeypatch, failure_mode, proxy_unit
):
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="blue")
    setting = _proxy_setting(tmp_path, monkeypatch, (proxy_unit + "\n").encode())
    queries = []

    def show(cmd, **_kw):
        queries.append(cmd[2])
        return _PROXY_OK.replace("caddy.service", proxy_unit)

    monkeypatch.setattr(subprocess, "check_output", show)
    events = []
    enabled_units = {"pm-host@blue.service"}
    reload_count = 0

    def run(cmd, check=False, **_kw):
        nonlocal reload_count
        events.append(tuple(cmd[1:]))
        if cmd[1] == "reload":
            setting.unlink(missing_ok=True)
        if cmd[1] == "reload" and failure_mode == "reload":
            reload_count += 1
            if reload_count == 1:
                raise subprocess.CalledProcessError(1, cmd)
        elif cmd[1] == "enable":
            enabled_units.add(cmd[2])
        elif cmd[1] == "disable":
            if failure_mode == "disable_old_boot" and cmd[2] == "pm-host@blue.service":
                raise subprocess.CalledProcessError(1, cmd)
            enabled_units.discard(cmd[2])
        return subprocess.CompletedProcess(cmd, 0)

    def verify_slot(target, slot):
        events.append(("verify_slot", slot, target.name))

    def verify_public(target):
        if failure_mode == "disable_old_boot":
            events.append(("verify_public", target.name))
            return
        if failure_mode == "mcp_timeout":
            raise subprocess.TimeoutExpired(["mcp"], 30)
        raise RuntimeError("public gate failed")

    def verify_public_runtime(target, *, rollback_id):
        assert rollback_id == (tmp_path / receive.ROLLBACK_PENDING).read_text().strip()
        events.append(("verify_public_runtime", target.name))

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify_host_slot", verify_slot)
    monkeypatch.setattr(receive, "verify_host_public", verify_public)
    monkeypatch.setattr(receive, "verify_host_public_runtime", verify_public_runtime)

    expected_exc = (
        subprocess.CalledProcessError
        if failure_mode in ("reload", "disable_old_boot")
        else (subprocess.TimeoutExpired if failure_mode == "mcp_timeout" else RuntimeError)
    )
    with pytest.raises(expected_exc):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    # Active slot (blue) was never stopped; rollback verified old slot health, reloaded Caddy,
    # and confirmed public traffic returned to old BEFORE stopping green.
    assert ("stop", "pm-host@blue.service") not in events
    idx_active_check = events.index(("is-active", "--quiet", "pm-host@blue.service"))
    idx_old_loopback = events.index(("verify_slot", "blue", dirs["old"].name))
    assert queries == [proxy_unit]
    assert [event for event in events if event[0] == "reload"] == [("reload", proxy_unit)] * 2
    idx_rollback_reload = len(events) - 1 - events[::-1].index(("reload", proxy_unit))
    idx_public_restored = events.index(("verify_public_runtime", dirs["old"].name))
    idx_disable_green = events.index(("disable", "pm-host@green.service"))
    idx_stop_green = events.index(("stop", "pm-host@green.service"))
    assert idx_active_check < idx_old_loopback < idx_rollback_reload < idx_public_restored < idx_stop_green
    assert idx_public_restored < idx_disable_green < idx_stop_green

    # Reboot state matches restored blue slot (even when failure happened after enabling green).
    assert enabled_units == {"pm-host@blue.service"}
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "blue\n"
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == "reverse_proxy 127.0.0.1:8788\n"
    assert (tmp_path / "host").resolve() == dirs["old"]
    assert (tmp_path / "host-previous").resolve() == dirs["history"]
    assert not (tmp_path / "host-green").exists()


@linux
@pytest.mark.parametrize("scenario", ["delayed", "missing", "stale", "duplicate", "wrong_commit", "stop_failed"])
def test_rollback_waits_for_proxy_generation_before_stopping_standby(tmp_path, monkeypatch, scenario):
    """The first response can still be from before the delayed forward reload."""
    from email.message import Message

    dirs = _setup_blue_green(tmp_path, monkeypatch)
    upstream = tmp_path / receive.HOST_UPSTREAM_FILE
    original = upstream.read_bytes()
    pending = tmp_path / receive.ROLLBACK_PENDING
    write = receive._write_file_atomic
    events, probes, gates = [], [], []

    def fail_after_dispatch(path, content, **kw):
        if path.name == receive.HOST_SLOT_FILE and content == "green\n":
            raise OSError("slot commit interrupted")
        write(path, content, **kw)

    def run(cmd, **kw):
        events.append(tuple(cmd[1:]))
        if cmd[1] == "stop":
            assert probes == ["old", "new", "restored"] and gates == [receive.PUBLIC]
            assert upstream.read_bytes() == original
            if scenario == "stop_failed":
                return subprocess.CompletedProcess(cmd, 1)
        return subprocess.CompletedProcess(cmd, 0)

    def open_runtime(req, **kw):
        marker = pending.read_text().strip()
        assert re.fullmatch("[0-9a-f]{32}", marker)
        assert upstream.read_bytes() == (
            f"header /api/runtime {receive.ROLLBACK_HEADER} {marker}\n".encode() + original
        )
        assert req.full_url == receive.PUBLIC + "/api/runtime"
        assert req.get_header("Cache-control") == "no-cache"
        assert marker not in str(req.header_items())
        # The delayed forward config becomes visible only on the second probe.
        phase = ["old", "new", "restored"][min(len(probes), 2)]
        probes.append(phase)
        release = "new" if phase == "new" or scenario == "wrong_commit" else "old"
        body = {
            "version": "4.4.old", "commit": dirs[release].name, "github_login": True,
        }
        response = io.BytesIO(json.dumps(body).encode())
        response.url = req.full_url
        response.headers = Message()
        if phase == "restored" and scenario != "missing":
            response.headers[receive.ROLLBACK_HEADER] = "stale" if scenario == "stale" else marker
            if scenario == "duplicate":
                response.headers[receive.ROLLBACK_HEADER] = marker
        return response

    monkeypatch.setattr(receive, "_write_file_atomic", fail_after_dispatch)
    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify_host_slot", lambda *_a: None)
    monkeypatch.setattr(receive, "urlopen", open_runtime)
    monkeypatch.setattr(receive, "check_cluster", gates.append)
    with pytest.raises(OSError, match="slot commit interrupted"):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)
    assert events.count(("reload", "caddy.service")) == 2
    assert ("stop", "pm-host@blue.service") not in events
    if scenario == "delayed":
        assert ("stop", "pm-host@green.service") in events
        assert not pending.exists()
        assert not (tmp_path / "host-green").is_symlink()
    else:
        assert (("stop", "pm-host@green.service") in events) == (scenario == "stop_failed")
        assert bool(gates) == (scenario == "stop_failed")
        assert pending.is_file()
        assert (tmp_path / "host-green").resolve() == dirs["new"]
        before = list(events)
        with pytest.raises(RuntimeError, match=receive.ROLLBACK_PENDING):
            receive.activate("host", dirs["new"], expected_current=dirs["old"].name)
        assert events == before


@linux
@pytest.mark.parametrize("rollback_failure", ["second_reload_fails", "old_slot_unhealthy", "public_not_restored"])
def test_blue_green_unconfirmed_rollback_keeps_standby_alive_and_linked(
    tmp_path, monkeypatch, capsys, rollback_failure
):
    """If rollback cannot confirm traffic returned to the old slot, keep standby running to avoid 502."""
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="blue")
    events = []
    enabled_units = {"pm-host@blue.service"}
    reload_count = 0

    def run(cmd, check=False, **_kw):
        nonlocal reload_count
        events.append(tuple(cmd[1:]))
        if cmd[1] == "reload":
            reload_count += 1
            if rollback_failure == "second_reload_fails" and reload_count == 2:
                raise subprocess.CalledProcessError(1, cmd)
        elif cmd[1] == "enable":
            enabled_units.add(cmd[2])
        elif cmd[1] == "disable":
            enabled_units.discard(cmd[2])
        return subprocess.CompletedProcess(cmd, 0)

    def verify_slot(target, slot):
        events.append(("verify_slot", slot, target.name))
        if rollback_failure == "old_slot_unhealthy" and slot == "blue":
            raise RuntimeError("old blue slot unhealthy")

    def verify_public_runtime(_target, *, rollback_id):
        if rollback_failure == "public_not_restored":
            raise RuntimeError("public still serving green")

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify_host_slot", verify_slot)
    monkeypatch.setattr(
        receive,
        "verify_host_public",
        lambda _t: (_ for _ in ()).throw(subprocess.TimeoutExpired(["mcp"], 30)),
    )
    monkeypatch.setattr(receive, "verify_host_public_runtime", verify_public_runtime)

    with pytest.raises(subprocess.TimeoutExpired):
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    # Standby (green) MUST stay running and host-green MUST stay linked to target.
    assert ("stop", "pm-host@green.service") not in events
    assert ("stop", "pm-host@blue.service") not in events
    assert (tmp_path / "host-green").resolve() == dirs["new"]
    assert (tmp_path / receive.HOST_UPSTREAM_FILE).read_text() == "reverse_proxy 127.0.0.1:8789\n"
    assert "pm-host@green.service" in enabled_units
    if rollback_failure == "old_slot_unhealthy":
        # Never even attempted second reload when old slot was unhealthy.
        assert reload_count == 1
    else:
        assert reload_count == 2
    err = capsys.readouterr().err
    assert "CRITICAL: blue/green rollback to pm-host@blue.service could not be confirmed" in err
    assert "keeping pm-host@green.service running" in err


@linux
def test_blue_green_verify_and_retention_and_invalid_slot_guards(tmp_path, monkeypatch, capsys):
    dirs = _setup_blue_green(tmp_path, monkeypatch, active_slot="green")
    (tmp_path / "host-blue").symlink_to(dirs["history"])
    (tmp_path / "backups").mkdir()

    # verify("host", ...) targets pm-host@green.service and 127.0.0.1:8789.
    seen_units = []
    seen_origins = []

    def show(cmd, **kw):
        if cmd[2] == "caddy.service":
            return _PROXY_OK
        seen_units.append(cmd[2])
        return "43210\n"

    monkeypatch.setattr(subprocess, "check_output", show)
    monkeypatch.setattr(
        Path,
        "samefile",
        lambda self, other: self == dirs["old"] / "bin/pm-host" and other == "/proc/43210/exe",
    )
    payload = {"version": "4.4.old", "commit": dirs["old"].name, "github_login": True}
    monkeypatch.setattr(
        receive,
        "fetch",
        lambda url, **kw: (seen_origins.append(url), json.dumps(payload).encode())[1],
    )
    monkeypatch.setattr(receive, "check_cluster", lambda _o: None)
    monkeypatch.setattr(receive, "check_root_installer_redirects", lambda _o: None)
    monkeypatch.setattr(receive, "check_mcp", lambda _t: None)
    monkeypatch.setattr(receive, "check_github", lambda _o: None)

    receive.verify("host", dirs["old"])
    assert seen_units == ["pm-host@green.service"]
    assert seen_origins == ["http://127.0.0.1:8789/api/runtime", receive.PUBLIC + "/api/runtime"]

    # retention_report protects both host-blue and host-green targets even when older than top 3.
    for idx in range(4):
        extra = tmp_path / "releases" / f"{idx + 10:040x}"
        extra.mkdir()
        os.utime(extra, (5000 + idx, 5000 + idx))
    os.utime(dirs["history"], (1, 1))
    os.utime(dirs["old"], (2, 2))
    report = receive.retention_report()
    assert dirs["history"].name not in report["review_releases"]
    assert dirs["old"].name not in report["review_releases"]

    # Non-zero stop of drained old slot logs warning without rolling back live cutover.
    def run_warn(cmd, check=False, **_kw):
        rc = 1 if cmd[1] == "stop" else 0
        return subprocess.CompletedProcess(cmd, rc)

    monkeypatch.setattr(subprocess, "run", run_warn)
    monkeypatch.setattr(receive, "verify_host_slot", lambda *_a: None)
    monkeypatch.setattr(receive, "verify_host_public", lambda *_a: None)
    receive.activate("host", dirs["new"], expected_current=dirs["old"].name)
    assert (tmp_path / receive.HOST_SLOT_FILE).read_text() == "blue\n"
    assert "warning: failed to stop drained slot pm-host@green.service" in capsys.readouterr().err

    # Invalid or symlinked host-slot fails closed.
    (tmp_path / receive.HOST_SLOT_FILE).write_text("yellow\n", encoding="utf-8")
    with pytest.raises(RuntimeError, match="invalid host-slot"):
        receive._active_host_slot()
    (tmp_path / receive.HOST_SLOT_FILE).unlink()
    (tmp_path / receive.HOST_SLOT_FILE).symlink_to(dirs["old"])
    with pytest.raises(RuntimeError, match="symbolic link not allowed"):
        receive._active_host_slot()


# Caddy upgrade coverage is kept in this registered residual test module so the
# Python residual manifest continues to describe every tracked Python file.
def _make_fake_caddy(path: Path, version: str) -> None:
    path.write_text(
        """#!/bin/sh
set -eu
case "${1:-}" in
  version)
    printf '%s\\n' "__VERSION__"
    ;;
  validate)
    config=''
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "--config" ]; then
        config=$2
        shift 2
      else
        shift
      fi
    done
    grep -q INVALID "$config" && exit 1
    printf 'Valid configuration\\n'
    ;;
  *)
    exit 0
    ;;
esac
""".replace("__VERSION__", version)
    )
    path.chmod(0o754)


def _make_caddy_archive(tmp_path: Path, version: str = "v2.11.9") -> Path:
    source = tmp_path / f"caddy-{version}"
    _make_fake_caddy(source, version)
    archive = tmp_path / f"caddy_2.11.9_linux_amd64_{version}.tar.gz"
    with tarfile.open(archive, "w:gz") as bundle:
        bundle.add(source, arcname="caddy")
    return archive


def _caddy_digest_environment(archive: Path) -> dict[str, str]:
    contents = archive.read_bytes()
    return {
        "CADDY_UPGRADE_TEST_DIGESTS": "1",
        "CADDY_UPGRADE_SHA256": hashlib.sha256(contents).hexdigest(),
        "CADDY_UPGRADE_SHA512": hashlib.sha512(contents).hexdigest(),
    }


def _run_caddy_upgrade_tool(
    args: list[str],
    *,
    caddy_bin: Path,
    caddyfile: Path,
    backup_dir: Path,
    restart_cmd: Path | str,
    archive: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    command = [
        "bash",
        str(ROOT / "deploy/production/upgrade-caddy.sh"),
        *args,
        "--caddy-bin",
        str(caddy_bin),
        "--caddyfile",
        str(caddyfile),
        "--backup-dir",
        str(backup_dir),
        "--restart-cmd",
        str(restart_cmd),
        "--no-setcap",
    ]
    if archive is not None:
        command.extend(["--archive", str(archive), "--arch", "amd64"])
    environment = os.environ.copy()
    if archive is not None:
        environment.update(_caddy_digest_environment(archive))
    if extra_env:
        environment.update(extra_env)
    return subprocess.run(command, cwd=ROOT, text=True, capture_output=True, env=environment)


def _write_fake_curl(path: Path) -> None:
    path.write_text(
        """#!/bin/sh
set -eu
output=/dev/null
version=1.1
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output)
            output=$2
            shift 2
            ;;
        --http2)
            version=${FAKE_CURL_HTTP2_VERSION:-2}
            shift
            ;;
        --write-out)
            shift 2
            ;;
        *)
            shift
            ;;
    esac
done
if [ "$output" != /dev/null ]; then
    printf '<html></html>\\n' > "$output"
fi
status=${FAKE_CURL_STATUS:-200}
if [ -n "${FAKE_CURL_STATE_FILE:-}" ]; then
    if [ -e "$FAKE_CURL_STATE_FILE" ]; then
        status=${FAKE_CURL_STATUS_AFTER_FIRST:-200}
    else
        : > "$FAKE_CURL_STATE_FILE"
    fi
fi
printf '%s %s' "$status" "$version"
"""
    )
    path.chmod(0o755)


def _caddy_upgrade_fixture(tmp_path: Path) -> tuple[Path, Path, Path, Path, Path]:
    caddy_bin = tmp_path / "bin/caddy"
    caddy_bin.parent.mkdir()
    _make_fake_caddy(caddy_bin, "v2.11.6")
    caddyfile = tmp_path / "Caddyfile"
    caddyfile.write_text("example.test { respond 200 }\n")
    backup_dir = tmp_path / "backups"
    restart_log = tmp_path / "restart.log"
    restart_cmd = tmp_path / "restart.sh"
    restart_cmd.write_text(f"#!/bin/sh\nprintf 'restart\\n' >> {restart_log!s}\n")
    restart_cmd.chmod(0o755)
    return caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_check_flags_8101_vulnerability(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, _ = _caddy_upgrade_fixture(tmp_path)

    result = _run_caddy_upgrade_tool(
        ["--check"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
    )

    assert result.returncode != 0
    assert "#8101" in result.stdout
    assert "Caddyfile validation: passed" in result.stdout


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_verifies_archive_backups_mode_and_restart(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    original = caddy_bin.read_bytes()
    original_mode = stat.S_IMODE(caddy_bin.stat().st_mode)

    result = _run_caddy_upgrade_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )

    assert result.returncode == 0, result.stdout + result.stderr
    assert caddy_bin.read_text().startswith("#!/bin/sh")
    assert "v2.11.9" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert stat.S_IMODE(caddy_bin.stat().st_mode) == original_mode
    previous = (backup_dir / "previous").resolve()
    assert previous.joinpath("caddy").read_bytes() == original
    assert stat.S_IMODE(previous.joinpath("caddy").stat().st_mode) == original_mode
    assert restart_log.read_text() == "restart\n"


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_rejects_tampered_archive_without_restart_or_change(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    tampered = tmp_path / "tampered.tar.gz"
    contents = bytearray(archive.read_bytes())
    contents[-1] ^= 0x01
    tampered.write_bytes(contents)
    original = caddy_bin.read_bytes()

    result = _run_caddy_upgrade_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=tampered,
        extra_env=_caddy_digest_environment(archive),
    )

    assert result.returncode != 0
    assert "SHA-256 mismatch" in result.stderr
    assert caddy_bin.read_bytes() == original
    assert not backup_dir.exists()
    assert not restart_log.exists()


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_invalid_caddyfile_aborts_before_live_binary_change(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    caddyfile.write_text("INVALID\n")
    original = caddy_bin.read_bytes()

    result = _run_caddy_upgrade_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )

    assert result.returncode != 0
    assert "candidate Caddyfile validation failed" in result.stderr
    assert caddy_bin.read_bytes() == original
    assert not backup_dir.exists()
    assert not restart_log.exists()


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_failed_post_check_auto_rolls_back(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    check_state = tmp_path / "check-state"
    post_check = tmp_path / "post-check.sh"
    post_check.write_text(
        f"""#!/bin/sh
count=0
if [ -f {check_state!s} ]; then count=$(cat {check_state!s}); fi
count=$((count + 1))
printf '%s' "$count" > {check_state!s}
[ "$count" -gt 1 ]
"""
    )
    post_check.chmod(0o755)

    result = _run_caddy_upgrade_tool(
        ["--upgrade", "--auto-rollback", "--post-check-cmd", str(post_check)],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )

    assert result.returncode != 0
    assert "Automatic rollback completed" in result.stdout
    assert "v2.11.6" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert restart_log.read_text() == "restart\nrestart\n"
    assert check_state.read_text() == "2"


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_explicit_rollback_restores_exact_previous_binary(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    original = caddy_bin.read_bytes()
    original_mode = stat.S_IMODE(caddy_bin.stat().st_mode)

    upgrade = _run_caddy_upgrade_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )
    assert upgrade.returncode == 0, upgrade.stdout + upgrade.stderr

    rollback = _run_caddy_upgrade_tool(
        ["--rollback"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        extra_env={"CADDY_UPGRADE_TEST_DIGESTS": "0"},
    )

    assert rollback.returncode == 0, rollback.stdout + rollback.stderr
    assert caddy_bin.read_bytes() == original
    assert stat.S_IMODE(caddy_bin.stat().st_mode) == original_mode
    assert restart_log.read_text() == "restart\nrestart\n"


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_rollback_rejects_mismatched_target_before_restart(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    upgrade = _run_caddy_upgrade_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )
    assert upgrade.returncode == 0, upgrade.stdout + upgrade.stderr
    previous = (backup_dir / "previous").resolve()
    assert previous.joinpath("caddy-bin.path").read_text().strip() == str(caddy_bin.resolve())

    mismatched = tmp_path / "other-bin/caddy"
    mismatched.parent.mkdir()
    _make_fake_caddy(mismatched, "v2.11.6")
    mismatched_before = mismatched.read_bytes()
    rollback = _run_caddy_upgrade_tool(
        ["--rollback"],
        caddy_bin=mismatched,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
    )
    assert rollback.returncode != 0
    assert "Caddy rollback target mismatch" in rollback.stderr
    assert mismatched.read_bytes() == mismatched_before
    assert restart_log.read_text() == "restart\n"
    assert "v2.11.9" in subprocess.check_output([str(caddy_bin), "version"], text=True)

    matching = _run_caddy_upgrade_tool(
        ["--rollback"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
    )
    assert matching.returncode == 0, matching.stdout + matching.stderr
    assert "v2.11.6" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert restart_log.read_text() == "restart\nrestart\n"


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_preserves_symlink_target_across_upgrade_and_rollback(tmp_path: Path) -> None:
    real_bin = tmp_path / "bin/caddy-real"
    real_bin.parent.mkdir()
    _make_fake_caddy(real_bin, "v2.11.6")
    caddy_link = tmp_path / "bin/caddy"
    caddy_link.symlink_to(real_bin)
    caddyfile = tmp_path / "Caddyfile"
    caddyfile.write_text("example.test { respond 200 }\n")
    backup_dir = tmp_path / "backups"
    restart_log = tmp_path / "restart.log"
    restart_cmd = tmp_path / "restart.sh"
    restart_cmd.write_text(f"#!/bin/sh\nprintf 'restart\\n' >> {restart_log!s}\n")
    restart_cmd.chmod(0o755)
    archive = _make_caddy_archive(tmp_path)

    upgrade = _run_caddy_upgrade_tool(
        ["--upgrade"],
        caddy_bin=caddy_link,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )
    assert upgrade.returncode == 0, upgrade.stdout + upgrade.stderr
    assert caddy_link.is_symlink()
    assert caddy_link.resolve() == real_bin.resolve()
    assert "v2.11.9" in subprocess.check_output([str(real_bin), "version"], text=True)

    rollback = _run_caddy_upgrade_tool(
        ["--rollback"],
        caddy_bin=caddy_link,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
    )
    assert rollback.returncode == 0, rollback.stdout + rollback.stderr
    assert caddy_link.is_symlink()
    assert caddy_link.resolve() == real_bin.resolve()
    assert "v2.11.6" in subprocess.check_output([str(real_bin), "version"], text=True)
    assert restart_log.read_text() == "restart\nrestart\n"


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_verify_url_5xx_fails_and_auto_rolls_back(tmp_path: Path) -> None:
    fake_bin = tmp_path / "fake-bin"
    fake_bin.mkdir()
    _write_fake_curl(fake_bin / "curl")
    path = f"{fake_bin}:{os.environ['PATH']}"

    plain = tmp_path / "plain"
    plain.mkdir()
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(plain)
    archive = _make_caddy_archive(plain)
    result = _run_caddy_upgrade_tool(
        ["--upgrade", "--verify-url", "https://example.test"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
        extra_env={"PATH": path, "FAKE_CURL_STATUS": "500"},
    )
    assert result.returncode != 0
    assert "v2.11.9" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert restart_log.read_text() == "restart\n"

    automatic = tmp_path / "automatic"
    automatic.mkdir()
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(automatic)
    archive = _make_caddy_archive(automatic)
    state_file = automatic / "curl-state"
    result = _run_caddy_upgrade_tool(
        ["--upgrade", "--auto-rollback", "--verify-url", "https://example.test"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
        extra_env={
            "PATH": path,
            "FAKE_CURL_STATE_FILE": str(state_file),
            "FAKE_CURL_STATUS": "500",
            "FAKE_CURL_STATUS_AFTER_FIRST": "200",
        },
    )
    assert result.returncode != 0
    assert "Automatic rollback completed" in result.stdout
    assert "v2.11.6" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert restart_log.read_text() == "restart\nrestart\n"


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_verify_url_rejects_http2_downgrade(tmp_path: Path) -> None:
    fake_bin = tmp_path / "fake-bin"
    fake_bin.mkdir()
    _write_fake_curl(fake_bin / "curl")
    caddy_bin, caddyfile, backup_dir, restart_cmd, _ = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)

    result = _run_caddy_upgrade_tool(
        ["--upgrade", "--verify-url", "https://example.test"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
        extra_env={
            "PATH": f"{fake_bin}:{os.environ['PATH']}",
            "FAKE_CURL_HTTP2_VERSION": "1.1",
        },
    )

    assert result.returncode != 0
    assert "negotiated HTTP/1.1, expected HTTP/2" in result.stderr


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_systemd_mainpid_executable_mismatch_fails(tmp_path: Path) -> None:
    fake_bin = tmp_path / "fake-bin"
    fake_bin.mkdir()
    systemctl = fake_bin / "systemctl"
    systemctl.write_text(
        """#!/bin/sh
set -eu
if [ "$1" = show ]; then
    printf '%s\\n' "$FAKE_MAINPID"
fi
"""
    )
    systemctl.chmod(0o755)
    sleeper = subprocess.Popen(["sleep", "30"])
    try:
        caddy_bin, caddyfile, backup_dir, _, _ = _caddy_upgrade_fixture(tmp_path)
        archive = _make_caddy_archive(tmp_path)
        result = _run_caddy_upgrade_tool(
            ["--upgrade"],
            caddy_bin=caddy_bin,
            caddyfile=caddyfile,
            backup_dir=backup_dir,
            restart_cmd="systemctl restart caddy.service",
            archive=archive,
            extra_env={
                "PATH": f"{fake_bin}:{os.environ['PATH']}",
                "FAKE_MAINPID": str(sleeper.pid),
            },
        )
    finally:
        sleeper.terminate()
        sleeper.wait(timeout=5)

    assert result.returncode != 0
    assert "executable mismatch" in result.stderr


@pytest.mark.skipif(sys.platform == "win32" or shutil.which("bash") is None, reason="POSIX bash script test")
def test_caddy_upgrade_auto_rollback_stops_when_restore_mv_fails(tmp_path: Path) -> None:
    fake_bin = tmp_path / "fake-bin"
    fake_bin.mkdir()
    fake_mv = fake_bin / "mv"
    fake_mv.write_text(
        """#!/bin/sh
set -eu
for argument in "$@"; do
    case "$argument" in
        *.rollback.*)
            exit 1
            ;;
    esac
done
exec /usr/bin/mv "$@"
"""
    )
    fake_mv.chmod(0o755)
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = _caddy_upgrade_fixture(tmp_path)
    archive = _make_caddy_archive(tmp_path)
    post_check = tmp_path / "post-check.sh"
    post_check.write_text("#!/bin/sh\nexit 1\n")
    post_check.chmod(0o755)

    result = _run_caddy_upgrade_tool(
        ["--upgrade", "--auto-rollback", "--post-check-cmd", str(post_check)],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
        extra_env={"PATH": f"{fake_bin}:{os.environ['PATH']}"},
    )

    assert result.returncode != 0
    assert restart_log.read_text() == "restart\n"
    assert "Automatic rollback completed" not in result.stdout + result.stderr
    assert "v2.11.9" in subprocess.check_output([str(caddy_bin), "version"], text=True)


def test_build_host_and_verifier_kit_include_pm_lake_merge():
    build_wf = yaml.load(
        (ROOT / ".github/workflows/build-host.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )
    build_step = next(
        s["run"]
        for s in build_wf["jobs"]["build"]["steps"]
        if "Build static Host" in str(s.get("name", ""))
    )
    assert "--bin pm-lake-merge" in build_step
    assert "release/pm-lake-merge" in build_step

    pkg_sh = (ROOT / "deploy/verifier-lanes/package.sh").read_text(encoding="utf-8")
    assert "pm-lake-merge" in pkg_sh
    assert '"$kit/bin/pm-lake-merge" --help' in pkg_sh


def test_lake_merge_dockerfile_shares_pinned_lean_mathlib_base():
    verifier_df = (ROOT / "deploy/verifier/Dockerfile").read_text(encoding="utf-8")
    lake_df = (ROOT / "deploy/lake-merge/Dockerfile").read_text(encoding="utf-8")

    verifier_from = re.findall(r"^FROM\s+(\S+)", verifier_df, re.M)
    lake_from = re.findall(r"^FROM\s+(\S+)", lake_df, re.M)
    assert len(verifier_from) == 1 and len(lake_from) == 1
    assert lake_from[0] == verifier_from[0]
    assert "@sha256:" in lake_from[0]
    assert not re.search(r"^RUN\s+", lake_df, re.M)
    assert "USER verifier" in lake_df
    assert 'ENTRYPOINT ["/usr/local/bin/pm-lake-merge-entrypoint"]' in lake_df


def test_lake_merge_compose_is_hardened_and_secret_free():
    raw = (ROOT / "deploy/lake-merge/compose.yml").read_text(encoding="utf-8")
    compose = yaml.load(raw, Loader=yaml.BaseLoader)
    svc = compose["services"]["lake-merge"]
    assert svc["read_only"] == "true"
    assert svc["init"] == "true"
    assert svc["cap_drop"] == ["ALL"]
    assert "no-new-privileges:true" in svc["security_opt"]
    assert "ghcr.io/proofmesh-org/proofmesh-lake-merge" in svc["image"]
    env = svc["environment"]
    for req in ("PM_MULTI_MERGE_HOST_URL", "PM_MULTI_MERGE_TOKEN", "PM_MULTI_MERGE_RECEIPT_KEY"):
        assert req in env and ":?" in env[req]
    example = (ROOT / "deploy/lake-merge/.env.example").read_text(encoding="utf-8")
    assert "\nPM_MULTI_MERGE_TOKEN=\n" in example
    assert "\nPM_MULTI_MERGE_RECEIPT_KEY=\n" in example


def test_lake_merge_workflow_contract():
    wf = yaml.load(
        (ROOT / ".github/workflows/lake-merge-image.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )
    assert wf["permissions"] == {"contents": "read"}
    jobs = wf["jobs"]
    assert set(jobs) == {"build", "publish"}
    assert "permissions" not in jobs["build"]
    assert jobs["publish"]["permissions"] == {"contents": "read", "packages": "write"}
    arches = {item["arch"] for item in jobs["build"]["strategy"]["matrix"]["include"]}
    assert arches == {"amd64", "arm64"}
    pub_cond = str(jobs["publish"]["if"])
    assert "ProofMesh-org/ProofMesh" in pub_cond


@linux
def test_lake_merge_shell_scripts_syntax_and_entrypoint(tmp_path: Path):
    entrypoint = ROOT / "deploy/lake-merge/entrypoint.sh"
    up_sh = ROOT / "deploy/lake-merge/up.sh"
    subprocess.run(["sh", "-n", str(entrypoint)], check=True)
    subprocess.run(["bash", "-n", str(up_sh)], check=True)

    stub_dir = tmp_path / "opt/proofmesh"
    stub_dir.mkdir(parents=True)
    patched = tmp_path / "entrypoint.sh"
    stub_bin = stub_dir / "pm-lake-merge"
    stub_bin.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\"\n", encoding="utf-8")
    stub_bin.chmod(0o755)
    lean_path_file = stub_dir / "lake-merge-lean-path"
    lean_path_file.write_text("/opt/mathlib:/opt/lean/lib/lean\n", encoding="utf-8")

    script_text = (
        entrypoint.read_text(encoding="utf-8")
        .replace("/opt/proofmesh/pm-lake-merge", str(stub_bin))
        .replace("/opt/proofmesh/lake-merge-lean-path", str(lean_path_file))
    )
    patched.write_text(script_text, encoding="utf-8")
    patched.chmod(0o755)

    res = subprocess.run([str(patched), "--help"], capture_output=True, text=True, check=True)
    assert res.stdout.strip() == "--help"

    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "PM_MULTI_MERGE_HOST_URL": "http://127.0.0.1:18788",
        "PM_MULTI_MERGE_TOKEN": "a" * 64,
        "PM_MULTI_MERGE_RECEIPT_KEY": "b" * 64,
        "PM_MULTI_MERGE_JOBS": "2",
        "PM_MULTI_MERGE_WORKER_ID": "test-worker",
        "PM_MULTI_MERGE_TOOLCHAIN": "leanprover/lean4:v4.36.0",
        "PM_MULTI_MERGE_BASELINE_MANIFEST_SHA256": "0" * 64,
    }
    res = subprocess.run(
        [str(patched), "run-once", "--jobs", "4"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    argv = res.stdout.splitlines()
    assert argv[0] == "run-once"
    assert "--host-url" in argv and "http://127.0.0.1:18788" in argv
    assert "--lean-path" in argv and "/opt/mathlib:/opt/lean/lib/lean" in argv
    assert "--sandbox" in argv and "direct-unsafe" in argv
    assert "--poll-secs" not in argv
    assert argv[-2:] == ["--jobs", "4"]

    if shutil.which("bash"):
        help_res = subprocess.run(
            ["bash", str(up_sh), "--help"], capture_output=True, text=True, check=True
        )
        assert "Usage: up.sh" in help_res.stdout


@linux
@pytest.mark.parametrize(("origin", "valid"), [
    ("", False), ("http://staging.example.invalid", False),
    ("https://staging.example.invalid/path", False),
    ("https://staging.example.invalid/", False),
    ("https://staging.example.invalid:0", False),
    ("https://staging.example.invalid:65536", False),
    ("https://staging.example.invalid", True),
    ("https://staging.example.invalid:8443", True),
])
def test_staging_origin_validation(origin, valid):
    result = subprocess.run(
        ["bash", str(ROOT / "scripts/validate_staging_origin.sh")],
        env={**os.environ, "PROOFMESH_STAGING_ORIGIN": origin},
        capture_output=True,
        text=True,
    )
    assert (result.returncode == 0) == valid

@linux
@pytest.mark.parametrize(("origin", "valid"), [
    ("", False), ("http://production.example.invalid", False),
    ("https://production.example.invalid/", False),
    ("https://production.example.invalid:0", False),
    ("https://production.example.invalid:65536", False),
    ("https://user:password@production.example.invalid", False),
    ("https://localhost", False), ("https://-production.invalid", False),
    ("https://" + "a" * 64 + ".invalid", False),
    ("https://production.example.invalid", True),
    ("https://production.example.invalid:8443", True),
])
def test_production_origin_required_and_validated(origin, valid):
    result = subprocess.run(
        ["bash", str(ROOT / "scripts/validate_production_origin.sh")],
        env={**os.environ, "PROOFMESH_PRODUCTION_ORIGIN": origin},
        capture_output=True, text=True,
    )
    assert (result.returncode == 0) == valid
    if valid:
        assert receive.validated_production_origin({"production_origin": origin}) == origin
    else:
        with pytest.raises(ValueError, match="production HTTPS origin"):
            receive.validated_production_origin({"production_origin": origin})


@linux
def test_receiver_origin_v1_capability(capsys):
    receive.receive(f"origin-v1 {FIXTURE_PRODUCTION_ORIGIN}", io.BytesIO())
    with pytest.raises(ValueError, match="trusted OAuth origin"):
        receive.receive("origin-v1 https://unexpected.example.invalid", io.BytesIO())
    assert capsys.readouterr().out == "production-origin-v1\n"


@linux
def test_receiver_trusted_oauth_config_and_old_receipt_origin(tmp_path, monkeypatch):
    valid = ["OTHER_SECRET=ignore-me\n",
             f'PROOFMESH_ORIGIN="{FIXTURE_PRODUCTION_ORIGIN}"\n']
    assert receive.parse_trusted_oauth_origin(valid) == FIXTURE_PRODUCTION_ORIGIN
    for lines in ([], valid + valid, ["PROOFMESH_ORIGIN=https://-bad.invalid\n"]):
        with pytest.raises(ValueError, match="PROOFMESH_ORIGIN"):
            receive.parse_trusted_oauth_origin(lines)
    old = tmp_path
    previous_origin = "https://previous.example.invalid"
    (old / "release.json").write_text(json.dumps({"production_origin": previous_origin}))
    called = []
    monkeypatch.setattr(receive, "_verify_runtime_origin", lambda origin, info, **kw: called.append(origin))
    receive.verify_host_public_runtime(old)
    assert called == [previous_origin]
    (old / "release.json").write_text("{}")
    receive.verify_host_public_runtime(old)
    assert called == [previous_origin, FIXTURE_PRODUCTION_ORIGIN]


@linux
def test_trusted_oauth_env_requires_root_permissions_and_rejects_symlink(tmp_path, monkeypatch):
    from types import SimpleNamespace

    path = tmp_path / "server.env"
    path.write_text(f"PROOFMESH_ORIGIN={FIXTURE_PRODUCTION_ORIGIN}\n", encoding="utf-8")
    monkeypatch.setattr(receive, "TRUSTED_OAUTH_ENV", path)
    monkeypatch.setattr(receive, "BASE", tmp_path)
    # The test runner is not root: simulate root ownership only, keep actual file mode.
    real_fstat = os.fstat
    with monkeypatch.context() as context:
        context.setattr(receive.os, "fstat", lambda fd: SimpleNamespace(
            st_uid=0, st_mode=real_fstat(fd).st_mode
        ))
        path.chmod(0o600)
        assert REAL_TRUSTED_OAUTH_ORIGIN() == FIXTURE_PRODUCTION_ORIGIN
        login = tmp_path / "github-login.env"
        path.rename(login)
        assert REAL_TRUSTED_OAUTH_ORIGIN() == FIXTURE_PRODUCTION_ORIGIN
        slot = tmp_path / receive.HOST_SLOT_FILE
        slot.write_text("blue\n")
        with pytest.raises(FileNotFoundError):
            REAL_TRUSTED_OAUTH_ORIGIN()
        slot.unlink()
        login.chmod(0o660)
        with pytest.raises(ValueError, match="root-owned and not writable"):
            REAL_TRUSTED_OAUTH_ORIGIN()
        login.chmod(0o600)
        path.write_text("PROOFMESH_ORIGIN=https://other.example.invalid\n")
        with pytest.raises(ValueError, match="conflicting trusted OAuth"):
            REAL_TRUSTED_OAUTH_ORIGIN()
        path.write_bytes(login.read_bytes())
        assert REAL_TRUSTED_OAUTH_ORIGIN() == FIXTURE_PRODUCTION_ORIGIN
        path.chmod(0o660)
        with pytest.raises(ValueError, match="root-owned and not writable"):
            REAL_TRUSTED_OAUTH_ORIGIN()
    path.chmod(0o600)
    link = tmp_path / "link.env"
    link.symlink_to(path)
    monkeypatch.setattr(receive, "TRUSTED_OAUTH_ENV", link)
    with pytest.raises(OSError):
        REAL_TRUSTED_OAUTH_ORIGIN()


@linux
def test_host_loopback_template_is_private_and_uses_shared_upstream():
    path = ROOT / "deploy" / "production" / receive.HOST_LOCAL_FILE
    directives = [s.strip() for s in path.read_text().splitlines() if s.strip() and not s.strip().startswith("#")]
    assert directives == [
        f"http://127.0.0.1:{receive.HOST_LOCAL_PORT} {{",
        "bind 127.0.0.1",
        "import {$PROOFMESH_PRODUCTION_ROOT:/opt/proofmesh/production}/host-upstream.caddy",
        "}",
    ]


@linux
@pytest.mark.parametrize("state", ["inactive", "static", "stable", "restarting", "denied", "invalid", "missing"])
def test_host_consumer_live_unit_inspection_is_read_only_and_redacted(tmp_path, monkeypatch, state):
    unit, key = receive.HOST_CONSUMERS[state == "missing"]
    monkeypatch.setattr(receive, "BASE", tmp_path)
    monkeypatch.setattr(receive, "HOST_CONSUMERS", ((unit, key),))

    def show(cmd, **kw):
        assert cmd == ["systemctl", "show", unit, "--property=Id,LoadState,ActiveState,MainPID"]
        assert kw["timeout"] == 5
        if state == "inactive":
            return f"Id={unit}\nLoadState=not-found\nActiveState=inactive\nMainPID=0\n"
        active = "activating" if state == "restarting" else "active"
        return f"Id={unit}\nLoadState=loaded\nActiveState={active}\nMainPID=4123\n"

    def environment(path):
        assert path == Path("/proc/4123/environ")
        assert state not in ("inactive", "restarting")
        if state == "denied":
            raise PermissionError("private-value")
        env = b"UNRELATED=private-value\0"
        if state not in ("static", "missing"):
            url = "http://127.0.0.1:8790/" if state != "invalid" else "http://127.0.0.1:private-value"
            env += f"{key}={url}\0".encode()
        return env

    monkeypatch.setattr(subprocess, "check_output", show)
    monkeypatch.setattr(Path, "read_bytes", environment)
    if state in ("restarting", "denied", "invalid", "missing"):
        with pytest.raises(RuntimeError, match=key) as error:
            receive._check_host_consumers()
        assert "private-value" not in str(error.value)
    else:
        assert receive._check_host_consumers() is (state == "stable")
    assert not list(tmp_path.iterdir())


@linux
@pytest.mark.parametrize("same_release", [False, True])
@pytest.mark.parametrize("port", [8788, 8789])
def test_blue_green_cannot_strand_consumers_on_either_slot(tmp_path, monkeypatch, port, same_release):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    before = _activation_links(tmp_path)
    monkeypatch.setattr(receive, "_consumer_endpoint", lambda *_: f"http://127.0.0.1:{port}/private")
    monkeypatch.setattr(subprocess, "run", lambda *_a, **_k: pytest.fail("unexpected mutation"))
    with pytest.raises(RuntimeError, match="pinned to a slot port") as exc:
        receive.activate("host", dirs["old" if same_release else "new"], expected_current=dirs["old"].name)
    assert all(key in str(exc.value) for _, key in receive.HOST_CONSUMERS)
    assert "private" not in str(exc.value)
    assert before == _activation_links(tmp_path)
    assert not (tmp_path / "host-green").exists()


@linux
@pytest.mark.parametrize("case", ["ok", "stale", "missing", "duplicate", "wrong_commit", "redirect", "oversize"])
def test_loopback_probe_requires_exact_runtime_and_rollback_headers(tmp_path, monkeypatch, case):
    from email.message import Message

    dirs = _setup_blue_green(tmp_path, monkeypatch)
    marker = "current-rollback"
    requested = []

    class Client:
        def __init__(self, host, port, *, timeout):
            assert (host, port, timeout) == ("127.0.0.1", 8790, 3)

        def request(self, method, path, *, headers):
            assert headers == {"Cache-Control": "no-cache"}
            requested.append((method, path))

        def getresponse(self):
            body = {"version": "4.4.old", "commit": dirs["new" if case == "wrong_commit" else "old"].name}
            response = io.BytesIO(json.dumps(body).encode() + (b" " * 65536 if case == "oversize" else b""))
            response.status = 302 if case == "redirect" else 200
            response.headers = Message()
            if case != "missing":
                response.headers[receive.ROLLBACK_HEADER] = "previous" if case == "stale" else marker
            if case == "duplicate":
                response.headers[receive.ROLLBACK_HEADER] = marker
            return response

        def close(self):
            requested.append("closed")

    monkeypatch.setattr(receive.http.client, "HTTPConnection", Client)
    if case == "ok":
        receive._verify_host_loopback(dirs["old"], rollback_id=marker)
    else:
        with pytest.raises(RuntimeError, match="loopback"):
            receive._verify_host_loopback(dirs["old"], rollback_id=marker)
    assert requested == [("GET", "/api/runtime"), "closed"]


@linux
@pytest.mark.parametrize("case", ["initial", "forward", "rollback", "restart", "success"])
def test_internal_proxy_gates_both_drain_directions(tmp_path, monkeypatch, case):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    events = []
    endpoint = "http://127.0.0.1:8790"
    monkeypatch.setattr(receive, "_consumer_endpoint", lambda *_: endpoint)
    pending = tmp_path / receive.ROLLBACK_PENDING

    def run(cmd, **kw):
        events.append(tuple(cmd[1:]))
        return subprocess.CompletedProcess(cmd, 0)

    def public(target):
        nonlocal endpoint
        if case == "restart":
            endpoint = None
        events.append(("public", target.name))

    def loopback(target, *, rollback_id=None):
        events.append(("loopback", target.name, rollback_id))
        if len(events) == 1 and case == "initial":
            raise RuntimeError("local unavailable")
        if target == dirs["new"] and case in ("forward", "rollback", "restart"):
            raise receive._RuntimeMismatch("local still on old")
        if rollback_id:
            assert rollback_id == pending.read_text().strip()
            if case == "rollback":
                raise receive._RuntimeMismatch("local did not roll back")

    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(receive, "verify_host_slot", lambda *_: None)
    monkeypatch.setattr(receive, "verify_host_public", public)
    monkeypatch.setattr(receive, "verify_host_public_runtime", lambda *a, **kw: None)
    monkeypatch.setattr(receive, "_verify_host_loopback", loopback)

    def activate():
        receive.activate("host", dirs["new"], expected_current=dirs["old"].name)

    if case == "success":
        activate()
        assert events.index(("loopback", dirs["new"].name, None)) < events.index(("disable", "pm-host@blue.service"))
        assert ("stop", "pm-host@blue.service") in events
    else:
        with pytest.raises(RuntimeError, match="local"):
            activate()
        assert ("stop", "pm-host@blue.service") not in events
        if case == "initial":
            assert events == [("loopback", dirs["old"].name, None)]
            assert not (tmp_path / "host-green").exists()
        elif case == "rollback":
            assert pending.exists() and (tmp_path / "host-green").resolve() == dirs["new"]
            assert ("stop", "pm-host@green.service") not in events
        else:
            confirmed = next(i for i, e in enumerate(events) if e[0] == "loopback" and e[2])
            assert confirmed < events.index(("stop", "pm-host@green.service"))
            assert not pending.exists()


@linux
def test_consumer_check_cli_never_exposes_ssh_control_or_changes_state(tmp_path, monkeypatch, capsys):
    dirs = _setup_blue_green(tmp_path, monkeypatch)
    (tmp_path / receive.HOST_LOCAL_FILE).touch()
    monkeypatch.setattr(sys, "argv", ["receive.py", "--check-host-consumers"])
    monkeypatch.delenv("SSH_ORIGINAL_COMMAND", raising=False)
    checks = []
    monkeypatch.setattr(receive, "_verify_host_loopback", checks.append)
    before = _activation_links(tmp_path)
    receive.main()
    assert "selected release" in capsys.readouterr().out
    assert checks == [dirs["old"]]
    assert _activation_links(tmp_path) == before
    monkeypatch.setenv("SSH_ORIGINAL_COMMAND", "status")
    monkeypatch.setattr(receive, "receive", lambda cmd, _stream: checks.append(cmd))
    receive.main()
    assert checks == [dirs["old"], "status"]


def test_production_promote_participant_alias_contract_and_guards(tmp_path: Path) -> None:
    workflow = yaml.load((ROOT / ".github/workflows/production.yml").read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    check_job = workflow["jobs"]["check-participant-alias"]
    assert set(check_job["needs"]) == {"plan", "publish-release"}
    for clause in (
        "github.event_name == 'push'",
        "github.ref == 'refs/heads/main'",
        "github.repository == 'ProofMesh-org/ProofMesh'",
        "github.event.repository.default_branch == 'main'",
    ):
        assert clause in check_job["if"]
    assert "new_image" not in check_job["if"]
    assert "environment" not in check_job
    assert check_job["permissions"] == {"contents": "read"}
    check_steps = check_job["steps"]
    compare_i = next(i for i, s in enumerate(check_steps) if s.get("id") == "compare")
    for step in check_steps:
        uses = step.get("uses")
        if uses:
            assert re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}", uses), uses

    job = workflow["jobs"]["promote-participant-alias"]
    assert set(job["needs"]) == {"plan", "publish-release", "check-participant-alias"}
    for clause in (
        "github.event_name == 'push'",
        "github.ref == 'refs/heads/main'",
        "github.repository == 'ProofMesh-org/ProofMesh'",
        "github.event.repository.default_branch == 'main'",
        "needs.check-participant-alias.outputs.needs_promotion == 'true'",
    ):
        assert clause in job["if"]
    assert "new_image" not in job["if"]
    assert job["environment"] == "release-ghcr"
    assert job["concurrency"] == {
        "group": "participant-v3-stable-alias",
        "cancel-in-progress": "false",
    }
    assert job["permissions"] == {"contents": "read", "packages": "write"}

    for name, j in (("check-participant-alias", check_job), ("promote-participant-alias", job)):
        job_dump = yaml.safe_dump(j)
        for forbidden in ("PRODUCTION_SSH_KEY", "VERIFIER_PRODUCTION_SSH_KEY", "RELEASE_APP_PRIVATE_KEY", "CLIENT_TOKEN"):
            assert forbidden not in job_dump, f"{name} leaked {forbidden}"

    steps = job["steps"]
    for step in steps:
        uses = step.get("uses")
        if uses:
            assert re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}", uses), uses

    guard_i = next(i for i, s in enumerate(steps) if s.get("id") == "guard")
    record_i = next(i for i, s in enumerate(steps) if s.get("id") == "previous")
    upload_i = next(i for i, s in enumerate(steps) if s.get("uses", "").startswith("actions/upload-artifact"))
    login_i = next(i for i, s in enumerate(steps) if s.get("uses", "").startswith("docker/login-action"))
    promo_i = next(i for i, s in enumerate(steps) if "Promote exact verified digest" in s.get("name", ""))
    assert guard_i < record_i < upload_i < login_i < promo_i
    assert steps[upload_i]["with"]["name"] == "participant-v3-promotion-audit-attempt-${{ github.run_attempt }}"
    assert steps[upload_i]["with"]["path"] == "participant-v3-promotion-audit.json"
    assert steps[login_i]["if"] == "steps.previous.outputs.already_promoted != 'true'"
    assert steps[promo_i]["if"] == "steps.previous.outputs.already_promoted != 'true'"
    assert "ghcr.io/proofmesh-org/proofmesh-verifier@$VERIFIED_DIGEST" in steps[promo_i]["run"]
    assert "imagetools create" in steps[promo_i]["run"]

    if sys.platform == "win32" or not shutil.which("jq"):
        return

    origin = tmp_path / "origin.git"
    repo = tmp_path / "repo"
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    calls_log = tmp_path / "docker-calls.jsonl"
    docker_stub = bin_dir / "docker"
    docker_stub.write_text(
        """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
with Path(os.environ["DOCKER_CALLS_LOG"]).open("a", encoding="utf-8") as fh:
    fh.write(json.dumps({"args": args}) + "\\n")

if args[:3] == ["buildx", "imagetools", "create"]:
    Path(os.environ["ALIAS_STATE"]).write_text(args[-1].split("@", 1)[1], encoding="utf-8")
    sys.exit(0)
if args[:3] == ["buildx", "imagetools", "inspect"]:
    target = args[3]
    is_alias = target.endswith(":participant-v3")
    if "--raw" in args:
        arches = os.environ.get("STUB_ARCHES", "amd64,arm64").split(",")
        print(json.dumps({"manifests": [{"platform": {"os": "linux", "architecture": a}} for a in arches]}))
        sys.exit(0)
    if is_alias:
        val = Path(os.environ["ALIAS_STATE"]).read_text(encoding="utf-8").strip()
        if val == "MISSING":
            sys.stderr.write("ERROR: manifest unknown\\n")
            sys.exit(1)
        if val == "ERROR":
            sys.stderr.write("ERROR: transient 503\\n")
            sys.exit(1)
        print(json.dumps(val))
        sys.exit(0)
    print(json.dumps(os.environ["RESOLVED_DIGEST"]))
    sys.exit(0)
sys.exit(2)
""",
        encoding="utf-8",
    )
    docker_stub.chmod(0o755)

    stable_tag = "participant-v3.99.2"
    image = f"ghcr.io/proofmesh-org/proofmesh-verifier:{stable_tag}"
    verified_digest = "sha256:" + "ab" * 32
    previous_digest = "sha256:" + "cd" * 32
    alias_state = tmp_path / "alias.state"
    alias_state.write_text(previous_digest, encoding="utf-8")

    git_env = {**os.environ, "GIT_ALLOW_PROTOCOL": "file"}
    subprocess.run(["git", "init", "-q", "--bare", str(origin)], check=True, env=git_env)
    subprocess.run(["git", "init", "-q", "-b", "main", str(repo)], check=True, env=git_env)
    subprocess.run(["git", "-C", str(repo), "config", "user.name", "test"], check=True)
    subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.invalid"], check=True)
    subprocess.run(["git", "-C", str(repo), "remote", "add", "origin", str(origin)], check=True)
    (repo / "deploy/verifier").mkdir(parents=True)
    (repo / "deploy/verifier/release-tag").write_text(stable_tag + "\n", encoding="utf-8")
    (repo / "deploy/verifier/compose.yml").write_text(
        f"services:\n  verifier:\n    image: {image}\n", encoding="utf-8"
    )
    subprocess.run(["git", "-C", str(repo), "add", "."], check=True)
    subprocess.run(["git", "-C", str(repo), "commit", "-qm", "release"], check=True)
    subprocess.run(["git", "-C", str(repo), "push", "-q", "origin", "main"], check=True, env=git_env)
    sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()

    receipt_path = repo / "candidate/production-publish-receipt/release.json"
    receipt_path.parent.mkdir(parents=True)
    receipt_path.write_text(
        json.dumps({"engine": sha, "image": image, "digest": verified_digest}),
        encoding="utf-8",
    )

    out_file = tmp_path / "gh_output"
    summary_file = tmp_path / "gh_summary"

    def run_step(script: str, **extra: str) -> subprocess.CompletedProcess:
        out_file.write_text("", encoding="utf-8")
        env = {
            **os.environ,
            "PATH": f"{bin_dir}:{os.environ['PATH']}",
            "GIT_ALLOW_PROTOCOL": "file",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_SHA": sha,
            "GITHUB_OUTPUT": str(out_file),
            "GITHUB_STEP_SUMMARY": str(summary_file),
            "RUNNER_TEMP": str(tmp_path),
            "DOCKER_CALLS_LOG": str(calls_log),
            "ALIAS_STATE": str(alias_state),
            "RESOLVED_DIGEST": verified_digest,
            "PLANNED_IMAGE": image,
            "RECEIPT_PATH": str(receipt_path),
            **extra,
        }
        return subprocess.run(["bash", "-c", script], cwd=repo, env=env, capture_output=True, text=True)

    # 1. check-participant-alias: existing immutable tag (new_image=false recovery) with stale stable digest -> needs_promotion=true.
    res_c = run_step(check_steps[compare_i]["run"])
    assert res_c.returncode == 0, res_c.stderr
    assert "needs_promotion=true" in out_file.read_text(encoding="utf-8")

    # 2. check-participant-alias: missing stable alias -> needs_promotion=true; transient inspect error -> fail closed.
    alias_state.write_text("MISSING", encoding="utf-8")
    res_cm = run_step(check_steps[compare_i]["run"])
    assert res_cm.returncode == 0, res_cm.stderr
    assert "needs_promotion=true" in out_file.read_text(encoding="utf-8")
    alias_state.write_text("ERROR", encoding="utf-8")
    assert run_step(check_steps[compare_i]["run"]).returncode != 0
    alias_state.write_text(previous_digest, encoding="utf-8")
    assert run_step(check_steps[compare_i]["run"], GITHUB_SHA="0" * 40).returncode != 0

    # 3. promote-participant-alias: fail closed on mismatched receipt engine SHA or single-arch index.
    assert run_step(steps[guard_i]["run"], GITHUB_SHA="0" * 40).returncode != 0
    assert run_step(steps[guard_i]["run"], STUB_ARCHES="amd64").returncode != 0

    # 4. Happy path: guard -> record (already_promoted=false) -> promote.
    res_g = run_step(steps[guard_i]["run"])
    assert res_g.returncode == 0, res_g.stderr
    assert f"requested_tag={stable_tag}" in out_file.read_text(encoding="utf-8")
    assert f"verified_digest={verified_digest}" in out_file.read_text(encoding="utf-8")

    res_r = run_step(steps[record_i]["run"], REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest)
    assert res_r.returncode == 0, res_r.stderr
    assert "already_promoted=false" in out_file.read_text(encoding="utf-8")
    audit = json.loads((repo / "participant-v3-promotion-audit.json").read_text(encoding="utf-8"))
    assert audit == {
        "alias": "ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3",
        "previous_digest": previous_digest,
        "requested_tag": stable_tag,
        "verified_digest": verified_digest,
        "github_sha": sha,
        "already_promoted": False,
    }

    res_p = run_step(steps[promo_i]["run"], VERIFIED_DIGEST=verified_digest)
    assert res_p.returncode == 0, res_p.stderr
    assert alias_state.read_text(encoding="utf-8").strip() == verified_digest

    # 5. Stable already matching receipt digest -> check-participant-alias returns needs_promotion=false
    #    and promote-participant-alias records already_promoted=true (no-op).
    res_c_noop = run_step(check_steps[compare_i]["run"])
    assert res_c_noop.returncode == 0, res_c_noop.stderr
    assert "needs_promotion=false" in out_file.read_text(encoding="utf-8")

    res_r_noop = run_step(steps[record_i]["run"], REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest)
    assert res_r_noop.returncode == 0, res_r_noop.stderr
    assert "already_promoted=true" in out_file.read_text(encoding="utf-8")
    audit_noop = json.loads((repo / "participant-v3-promotion-audit.json").read_text(encoding="utf-8"))
    assert audit_noop["already_promoted"] is True
    assert audit_noop["previous_digest"] == verified_digest

    # 6. Fail closed on stale release-tag after main moves forward.
    (repo / "deploy/verifier/release-tag").write_text("participant-v3.99.3\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(repo), "commit", "-aqm", "advance"], check=True)
    subprocess.run(["git", "-C", str(repo), "push", "-q", "origin", "main"], check=True, env=git_env)
    assert run_step(steps[guard_i]["run"]).returncode != 0
