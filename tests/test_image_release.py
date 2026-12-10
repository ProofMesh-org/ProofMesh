"""Contracts of the verifier image release hand-off (issue #274).

Covers the two release scripts and the workflow that drives them:

* ``scripts/image_manifest.py`` must agree with the Host on ``baseline_id``, so a
  Worker admitted with the generated policy matches the digests baked into it;
* ``runtime.json`` must remain usable by ``scripts/build_worker.py --runtime-json``,
  which is how the Worker bundle picks up image digests;
* ``scripts/check_verifier_image.py`` must keep the Dockerfile's static hardening
  properties and fail when they regress;
* ``.github/workflows/images.yml`` must stay syntactically valid and internally
  consistent (declared jobs/inputs/steps).
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import sys

import pytest

from proofmesh.admission import AdmissionPolicy

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "scripts" / "image_manifest.py"
CHECKER = ROOT / "scripts" / "check_verifier_image.py"
WORKFLOW = ROOT / ".github" / "workflows" / "images.yml"

SHA = "a" * 64
OTHER = "b" * 64
MANIFEST_SHA = "c" * 64
COMMIT = "d" * 40
L1 = f"ghcr.io/proofmesh-org/proofmesh-verifier@sha256:{SHA}"
L2 = f"ghcr.io/proofmesh-org/proofmesh-verifier@sha256:{OTHER}"


def emit(tmp_path, *extra, expect=0):
    out = tmp_path / "handoff"
    args = [sys.executable, str(MANIFEST), "--out-dir", str(out),
            "--lean-toolchain", "leanprover/lean4:v4.36.0",
            "--lake-manifest-sha256", MANIFEST_SHA,
            "--project-revision", COMMIT,
            "--l1", L1, *extra]
    done = subprocess.run(args, capture_output=True, text=True, timeout=60)
    assert done.returncode == expect, done.stderr
    return out, done


def test_policy_baseline_matches_the_host(tmp_path):
    out, _ = emit(tmp_path, "--probe", "project=Mathlib")
    policy = AdmissionPolicy(out / "admission-policy.json")
    runtime = json.loads((out / "runtime.json").read_text(encoding="utf-8"))
    # The Host fingerprints {"baseline", "probes"}; the Worker embeds that same id.
    assert runtime["baseline_id"] == policy.baseline_id
    assert policy.baseline["project_revision"] == COMMIT
    assert policy.ttl == 3600


def test_runtime_json_shape_is_what_the_worker_bundle_consumes(tmp_path):
    out, _ = emit(tmp_path, "--l2", L2, "--probe", "project=Mathlib")
    runtime = json.loads((out / "runtime.json").read_text(encoding="utf-8"))
    assert runtime["backend"] == "docker"
    assert runtime["lean_toolchain"] == "leanprover/lean4:v4.36.0"
    assert runtime["images"]["l1"] == L1 and runtime["images"]["l2"] == L2

    bundle_dir = tmp_path / "bundle"
    done = subprocess.run([sys.executable, str(ROOT / "scripts" / "build_worker.py"),
                           "--out", str(bundle_dir), "--runtime-json", str(out / "runtime.json")],
                          cwd=ROOT, capture_output=True, text=True, timeout=300)
    assert done.returncode == 0, done.stdout + done.stderr
    manifest = json.loads((bundle_dir / "worker-bundle.json").read_text(encoding="utf-8"))
    assert manifest["runtime"] == runtime
    assert L1 in manifest["argv"] and L2 in manifest["argv"]


def test_output_is_deterministic(tmp_path):
    args = (tmp_path, "--probe", "project=Mathlib",
            "--image-profile", f"{L1}=heavy", "--prewarmed", f"Mathlib.Core@{MANIFEST_SHA}")
    first, _ = emit(*args)
    second, _ = emit(*args)
    for name in ("runtime.json", "admission-policy.json", "summary.md"):
        assert (first / name).read_bytes() == (second / name).read_bytes()


def test_profiles_land_in_the_policy(tmp_path):
    out, _ = emit(tmp_path, "--probe", "project=Mathlib",
                  "--image-profile", f"{L1}=heavy", "--prewarmed", f"Mathlib.Core@{MANIFEST_SHA}")
    policy = AdmissionPolicy(out / "admission-policy.json")
    assert policy.image_profiles[L1]["profile"] == "heavy"
    assert policy.image_profiles[L1]["prewarmed_modules"] == (f"Mathlib.Core@{MANIFEST_SHA}",)


@pytest.mark.parametrize("extra, message", [
    (("--probe", "project=Mathlib", "--l2", "ghcr.io/x/y@sha256:abc"), "invalid l2 image"),
    (("--probe", "project=Mathlib", "--digest", f"riscv64=sha256:{SHA}"), "unsupported arch"),
    ((), "project baselines need at least one --probe"),
    (("--probe", "project=Mathlib", "--session-seconds", "999999"), "session_seconds"),
    (("--probe", "project=Mathlib",
      "--image-profile", f"ghcr.io/other/img@sha256:{MANIFEST_SHA}=heavy"), "not one of the approved"),
    (("--probe", "project=Mathlib", "--prewarmed", f"Mathlib@{MANIFEST_SHA}"), "profiled as heavy"),
    (("--probe", "project=Mathlib", "--probe", "project=Mathlib"), "duplicate probe"),
    (("--baseline-kind", "goldbach", "--goldbach-commit", COMMIT, "--probe", "project=Mathlib"),
     "must not declare probes"),
])
def test_invalid_inputs_exit_non_zero(tmp_path, extra, message):
    _, done = emit(tmp_path, *extra, expect=2)
    assert message in done.stderr


def test_goldbach_baseline_has_no_probes(tmp_path):
    out, _ = emit(tmp_path, "--baseline-kind", "goldbach", "--goldbach-commit", COMMIT)
    policy = AdmissionPolicy(out / "admission-policy.json")
    assert "probes" not in json.loads((out / "admission-policy.json").read_text(encoding="utf-8"))
    assert policy.goldbach is True


def test_goldbach_policy_with_profiles_matches_the_host(tmp_path):
    """A Goldbach policy carries no probes key, so the Host hashes the baseline alone."""
    out, _ = emit(tmp_path, "--baseline-kind", "goldbach", "--goldbach-commit", COMMIT,
                  "--image-profile", f"{L1}=heavy", "--prewarmed", f"Mathlib.Core@{MANIFEST_SHA}")
    policy = AdmissionPolicy(out / "admission-policy.json")
    runtime = json.loads((out / "runtime.json").read_text(encoding="utf-8"))
    assert policy.goldbach is True
    assert runtime["baseline_id"] == policy.baseline_id
    assert policy.image_profiles[L1]["baseline_id"] == policy.baseline_id
    assert policy.image_profiles[L1]["profile"] == "heavy"


def test_manifest_job_references_digests_never_tags():
    """The generator rejects tags; a concurrent release can repoint a tag."""
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    job = document["jobs"]["manifest"]
    step = next(step for step in job["steps"] if "run" in step)
    env = step["env"]
    assert "BASIC_DIGEST" in env and "HEAVY_DIGEST" in env
    assert "BASIC_REF" not in env and "HEAVY_REF" not in env
    assert "@${BASIC_DIGEST}" in step["run"]
    # Only the selected tier contributes a profile: an unapproved target is rejected.
    assert '--image-profile "$heavy_ref=heavy"' in step["run"]
    assert '--image-profile "$basic_ref=basic"' in step["run"]


def test_release_tags_are_content_addressed_and_builds_use_the_sampled_revision():
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    # Serialize the same build target; content hashed into build_key changes the tag.
    group = document["concurrency"]["group"]
    for token in ("image_name", "project_repo", "project_ref", "context_subdir",
                  "baseline_kind", "runtime_tier"):
        assert token in group, token
    for name in ("basic", "heavy"):
        job = document["jobs"][name]
        checkouts = [step for step in job["steps"]
                     if step.get("uses", "").startswith("actions/checkout")
                     and step.get("with", {}).get("path") == "project"]
        assert checkouts, f"{name} does not check the project out"
        for checkout in checkouts:
            assert checkout["with"]["ref"] == "${{ needs.context.outputs.project_revision }}"
    basic_ref = next(step for step in document["jobs"]["basic"]["steps"] if step.get("id") == "ref")
    assert "${{ needs.context.outputs.build_key }}" in basic_ref["run"]
    heavy_ref = next(step for step in document["jobs"]["heavy"]["steps"] if step.get("id") == "heavyref")
    assert "${{ needs.context.outputs.build_key }}" in heavy_ref["run"]
    merge = next(step for step in document["jobs"]["heavy-merge"]["steps"] if step.get("id") == "merge")
    assert "${{ needs.context.outputs.build_key }}" in merge["run"]
    # build_key must hash every input that changes the image bytes, including the
    # build definition itself (two ProofMesh refs can ship different Dockerfiles).
    read = next(step for step in document["jobs"]["context"]["steps"] if step.get("id") == "read")
    for token in ("context_subdir", "community_targets", "baseline_kind",
                  "runtime_tier", "prewarmed_modules"):
        assert token in read["run"], token
    assert "dockerfile_sha256" in read["run"]
    assert 'sha256sum "${SERVER_DIR}/deploy/Dockerfile.verifier"' in read["run"]
    assert "build_key=$(printf" in read["run"] and '"$dockerfile_sha256"' in read["run"]
    assert "build_key=$build_key" in read["run"]
    assert "dockerfile_sha256=$dockerfile_sha256" in read["run"]
    # The job summary records it so a hand-off can be traced to one recipe.
    assert "| dockerfile_sha256 |" in read["run"]


def test_heavy_merge_joins_and_reads_by_digest():
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    heavy_steps = document["jobs"]["heavy"]["steps"]
    build = next(step for step in heavy_steps
                 if step.get("uses", "").startswith("docker/build-push-action")
                 and step.get("id") == "build")
    assert build["with"]["push"] == "${{ inputs.publish }}"
    record = next(step for step in heavy_steps
                  if "immutable digest" in step.get("name", ""))
    assert "${{ steps.build.outputs.digest }}" in record["run"]
    assert "'^sha256:[0-9a-f]{64}$'" in record["run"]
    upload = next(step for step in heavy_steps
                  if step.get("uses", "").startswith("actions/upload-artifact"))
    assert upload["with"]["name"] == "heavy-digest-${{ matrix.arch }}"
    assert upload["with"]["if-no-files-found"] == "error"
    merge_steps = document["jobs"]["heavy-merge"]["steps"]
    download = next(step for step in merge_steps
                    if step.get("uses", "").startswith("actions/download-artifact"))
    assert download["with"]["pattern"] == "heavy-digest-*"
    assert download["with"]["merge-multiple"] is True
    merge = next(step for step in merge_steps if step.get("id") == "merge")
    script = merge["run"]
    # Digests come from the artifacts and are format-checked before use.
    assert "digest-${arch}.txt" in script and "'^sha256:[0-9a-f]{64}$'" in script
    assert "missing per-architecture digest artifact" in script
    # Merge and read-back both use @sha256 references, never mutable per-arch tags.
    assert 'imagetools create --metadata-file merged-metadata.json -t "$ref"' in script
    assert '"${image}@${amd64_digest}" "${image}@${arm64_digest}"' in script
    assert 'imagetools inspect "${image}@${manifest_digest}"' in script
    assert "heavy-amd64-${key}" not in script and "heavy-arm64-${key}" not in script
    # ``--metadata-file`` emits flat dotted keys, so jq must use the bracket form;
    # the nested-object form silently yields null and ``-e`` then fails.
    assert 'jq -er \'.["containerimage.digest"]\' merged-metadata.json' in script
    assert "jq -er '.containerimage.digest'" not in script
    # The digest surfaced to the manifest job is the merged list digest.
    assert 'echo "digest=$manifest_digest"' in script


def test_manifest_summary_records_the_build_definition(tmp_path):
    out, _ = emit(tmp_path, "--probe", "project=Mathlib",
                  "--dockerfile-sha256", MANIFEST_SHA)
    summary = (out / "summary.md").read_text(encoding="utf-8")
    assert f"| dockerfile sha256 | `{MANIFEST_SHA}` |" in summary
    _, done = emit(tmp_path, "--probe", "project=Mathlib",
                   "--dockerfile-sha256", "not-a-digest", expect=2)
    assert "invalid Dockerfile sha256" in done.stderr


def test_project_checkouts_never_persist_credentials():
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    project_checkouts = []
    for name, job in document["jobs"].items():
        for step in job.get("steps", []):
            if (step.get("uses", "").startswith("actions/checkout")
                    and step.get("with", {}).get("path") == "project"):
                project_checkouts.append((name, step))
    assert {name for name, _ in project_checkouts} == {"context", "basic", "heavy"}
    for name, step in project_checkouts:
        assert step["with"].get("persist-credentials") is False, name
    # The build jobs also strip the checkout metadata before the context is copied.
    for name in ("basic", "heavy"):
        drop = [step for step in document["jobs"][name]["steps"]
                if "Drop the checkout metadata" in step.get("name", "")]
        assert drop, f"{name} does not strip .git"
        script = drop[0]["run"]
        assert 'rm -rf' in script and "project/.git" in script
        build = [step for step in document["jobs"][name]["steps"]
                 if step.get("uses", "").startswith("docker/build-push-action")]
        assert build, name
        # The copy happens after the strip: docker build must come later in the list.
        assert document["jobs"][name]["steps"].index(build[0]) > \
            document["jobs"][name]["steps"].index(drop[0])


@pytest.mark.skipif(sys.platform == "win32", reason="the guard script is POSIX shell")
def test_pipeline_rejects_a_toolchain_the_image_does_not_ship(tmp_path):
    """A project pinning a version the Dockerfile does not build must fail up front."""
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    read = next(step for step in document["jobs"]["context"]["steps"] if step.get("id") == "read")
    script = read["run"]
    for expression, value in (
        ("${{ inputs.context_subdir }}", "lean"),
        ("${{ inputs.project_repo }}", "org/project"),
        ("${{ inputs.project_ref }}", "main"),
        ("${{ inputs.community_targets }}", ""),
        ("${{ inputs.baseline_kind }}", "project"),
        ("${{ inputs.runtime_tier }}", "basic"),
        ("${{ inputs.prewarmed_modules }}", ""),
        ("${{ github.repository_owner }}", "Owner"),
    ):
        script = script.replace(expression, value)

    def run_case(toolchain: str):
        project = tmp_path / "project"
        server = tmp_path / "server"
        (project / "lean").mkdir(parents=True, exist_ok=True)
        (server / "deploy").mkdir(parents=True, exist_ok=True)
        (project / "lean" / "lean-toolchain").write_text(toolchain + "\n", encoding="utf-8")
        (project / "lean" / "lake-manifest.json").write_text("{}\n", encoding="utf-8")
        (server / "deploy" / "Dockerfile.verifier").write_text(
            "ARG LEAN_VERSION=4.36.0\nARG LEAN_SHA256=" + "a" * 64 + "\n", encoding="utf-8")
        subprocess.run(["git", "init", "-q"], cwd=project, check=True)
        subprocess.run(["git", "-c", "user.email=t@example.invalid", "-c", "user.name=t",
                        "add", "."], cwd=project, check=True)
        subprocess.run(["git", "-c", "user.email=t@example.invalid", "-c", "user.name=t",
                        "commit", "-qm", "seed"], cwd=project, check=True)
        output = tmp_path / "gh_output"
        output.write_text("", encoding="utf-8")
        summary = tmp_path / "gh_summary"
        summary.write_text("", encoding="utf-8")
        env = {**os.environ, "PROJECT_DIR": "project", "SERVER_DIR": "server",
               "GITHUB_OUTPUT": str(output), "GITHUB_STEP_SUMMARY": str(summary)}
        return subprocess.run(["bash", "-euo", "pipefail", "-c", script], cwd=tmp_path,
                              capture_output=True, text=True, timeout=120, env=env), output

    ok, outputs = run_case("leanprover/lean4:v4.36.0")
    assert ok.returncode == 0, ok.stderr
    written = outputs.read_text(encoding="utf-8")
    assert "build_key=" in written
    assert "dockerfile_sha256=" in written
    mismatch, _ = run_case("leanprover/lean4:v4.40.0")
    assert mismatch.returncode != 0
    assert "deploy/Dockerfile.verifier builds v4.36.0" in mismatch.stderr
    assert "ARG LEAN_VERSION" in mismatch.stderr


def test_worker_binding_authorizes_the_heavy_tier(tmp_path):
    """Without a binding the Host degrades to basic even for a published heavy image."""
    out, _ = emit(tmp_path, "--probe", "project=Mathlib",
                  "--image-profile", f"{L1}=heavy", "--prewarmed", f"Mathlib.Core@{MANIFEST_SHA}")
    plain = AdmissionPolicy(out / "admission-policy.json")
    capabilities = {"modules_image": L1, "modules_baseline_id": plain.baseline_id,
                    "module_builds": [f"Mathlib.Core@{MANIFEST_SHA}"], "modules": ["Mathlib.Core"]}
    degraded = plain.authorized_environment("w1", "alice", capabilities)
    assert degraded["profile"] == "basic" and degraded["modules"] == []
    assert "退化为 basic" in (out / "summary.md").read_text(encoding="utf-8")

    bound_out = tmp_path / "bound"
    args = [sys.executable, str(MANIFEST), "--out-dir", str(bound_out),
            "--lean-toolchain", "leanprover/lean4:v4.36.0",
            "--lake-manifest-sha256", MANIFEST_SHA, "--project-revision", COMMIT,
            "--l1", L1, "--probe", "project=Mathlib",
            "--image-profile", f"{L1}=heavy", "--prewarmed", f"Mathlib.Core@{MANIFEST_SHA}",
            "--worker-binding", f"w1=alice@{L1}"]
    done = subprocess.run(args, capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    bound = AdmissionPolicy(bound_out / "admission-policy.json")
    authorized = bound.authorized_environment("w1", "alice", capabilities)
    assert authorized is not None
    assert authorized["profile"] == "heavy"
    assert authorized["modules"] == [f"Mathlib.Core@{MANIFEST_SHA}"]
    assert authorized["image"] == L1
    # A different member may not borrow the binding.
    assert bound.authorized_environment("w1", "bob", capabilities) is None


@pytest.mark.parametrize("extra, message", [
    (("--worker-binding", f"w1=alice@ghcr.io/other/img@sha256:{SHA}"), "not one of the approved"),
    (("--worker-binding", f"bad worker=alice@{L1}"), "invalid worker id"),
    (("--worker-binding", f"w1=@{L1}"), "invalid member id"),
    (("--worker-binding", f"w1=alice@{L1}", "--worker-binding", f"w1=bob@{L1}"), "duplicate worker binding"),
])
def test_invalid_worker_bindings_exit_non_zero(tmp_path, extra, message):
    _, done = emit(tmp_path, "--probe", "project=Mathlib", *extra, expect=2)
    assert message in done.stderr



def test_checker_accepts_the_shipped_dockerfile():
    done = subprocess.run([sys.executable, str(CHECKER), str(ROOT / "deploy" / "Dockerfile.verifier")],
                          capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stdout


@pytest.mark.parametrize("mutation, failed", [
    ("remove_user", "non-root build user"),
    ("uid_zero", "non-root build user"),
    ("docker_socket", "no Docker socket"),
    ("no_checksum", "Lean asset checksum"),
    ("no_arm64", "Lean build args"),
    ("no_prewarmed", "prewarmed context"),
])
def test_checker_catches_dockerfile_regressions(tmp_path, mutation, failed):
    source = (ROOT / "deploy" / "Dockerfile.verifier").read_text(encoding="utf-8")
    text = {
        "remove_user": re.sub(r"^USER verifier$", "# user removed", source, flags=re.MULTILINE),
        "uid_zero": source.replace("-u 1000", "-u 0"),
        "docker_socket": source.replace("USER verifier", "VOLUME /var/run/docker.sock\nUSER verifier", 1),
        "no_checksum": source.replace("sha256sum -c -", "true"),
        "no_arm64": re.sub(r"^ARG LEAN_ARM64_SHA256=.*$", "", source, flags=re.MULTILINE),
        "no_prewarmed": re.sub(r"^COPY --from=prewarmed.*$", "", source, flags=re.MULTILINE),
    }[mutation]
    target = tmp_path / "Dockerfile.verifier"
    target.write_text(text, encoding="utf-8")
    done = subprocess.run([sys.executable, str(CHECKER), str(target)],
                          capture_output=True, text=True, timeout=60)
    assert done.returncode == 1
    assert failed in done.stdout


def test_workflow_is_internally_consistent():
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    jobs = document["jobs"]
    assert {"check", "context", "basic", "heavy", "heavy-merge", "manifest"} <= set(jobs)
    assert list(document[True]["workflow_dispatch"]["inputs"])  # PyYAML parses `on` as boolean

    declared = set(document[True]["workflow_dispatch"]["inputs"])
    for name, job in jobs.items():
        for need in job.get("needs", []):
            assert need in jobs, f"{name} needs undeclared job {need}"
        assert name not in job.get("needs", []), f"{name} needs itself"
        for step in job.get("steps", []):
            assert "uses" in step or "run" in step, f"{name} has a step without run/uses"
        text = json.dumps(job)
        for kind, target in re.findall(r"\$\{\{\s*(needs|steps|inputs|matrix)\.([A-Za-z0-9_.-]+)", text):
            if kind == "needs":
                assert target.split(".")[0] in job.get("needs", []), f"{name}: needs.{target}"
            elif kind == "steps":
                ids = {step.get("id") for step in job.get("steps", [])}
                assert target.split(".")[0] in ids, f"{name}: steps.{target}"
            elif kind == "inputs":
                assert target in declared, f"{name}: inputs.{target}"
            else:
                assert "matrix" in job.get("strategy", {}), f"{name}: matrix.{target}"

    basic_build = next(step for step in jobs["basic"]["steps"]
                       if step.get("uses", "").startswith("docker/build-push-action"))
    assert basic_build["with"]["platforms"] == "linux/amd64,linux/arm64"
    assert basic_build["with"]["target"] == "basic"
    assert jobs["heavy"]["strategy"]["matrix"]["arch"] == ["amd64", "arm64"]
