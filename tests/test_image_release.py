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


def test_release_tags_are_revision_scoped_and_builds_use_the_sampled_revision():
    yaml = pytest.importorskip("yaml")
    document = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    # Serialize only the same target; different revisions must not share tags.
    assert "image_name" in document["concurrency"]["group"]
    for name in ("basic", "heavy"):
        job = document["jobs"][name]
        checkouts = [step for step in job["steps"]
                     if step.get("uses", "").startswith("actions/checkout")
                     and step.get("with", {}).get("path") == "project"]
        assert checkouts, f"{name} does not check the project out"
        for checkout in checkouts:
            assert checkout["with"]["ref"] == "${{ needs.context.outputs.project_revision }}"
    heavy_tag = document["jobs"]["heavy"]["steps"]
    tag_steps = [step for step in heavy_tag if "heavyref" in str(step.get("id"))]
    assert tag_steps and "${short}" in tag_steps[0]["run"]
    merge = next(step for step in document["jobs"]["heavy-merge"]["steps"] if step.get("id") == "merge")
    assert "${short}" in merge["run"]
    basic_ref = next(step for step in document["jobs"]["basic"]["steps"] if step.get("id") == "ref")
    assert "${short}" in basic_ref["run"]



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
