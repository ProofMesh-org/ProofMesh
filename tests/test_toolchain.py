"""Keep the pinned Lean toolchain in one place, and rank projects by it.

``proofmesh.toolchain`` owns the pin; this module proves that the declarative
copies (verifier Dockerfile, CI workflow) and the test fixtures follow it, that
the release digest is paired with the version (DEBT-8), and that local project
discovery prefers a matching toolchain over a warm-but-stale Mathlib cache
(REF-2).
"""

import json
import re
from pathlib import Path

import pytest

from proofmesh import local_config, toolchain

ROOT = Path(__file__).resolve().parent.parent


def test_pin_is_a_consistent_toolchain_spelling():
    assert toolchain.TOOLCHAIN == f"leanprover/lean4:v{toolchain.VERSION}"
    assert toolchain.ELAN_TOOLCHAIN_DIR == f"leanprover--lean4---v{toolchain.VERSION}"
    assert toolchain.matches(f"leanprover/lean4:v{toolchain.VERSION}")
    assert toolchain.matches(toolchain.VERSION) and toolchain.matches(f"v{toolchain.VERSION}")
    assert not toolchain.matches("leanprover/lean4:v4.35.0")
    assert toolchain.normalize("not a toolchain") is None


def test_lean_version_output_is_parsed_against_the_pin():
    output = f"Lean (version {toolchain.VERSION}, arm64-apple-darwin, commit deadbeef)"
    assert toolchain.version_in(output) == toolchain.VERSION
    assert toolchain.matches_output(output)
    assert toolchain.version_in("Lean (version 4.35.0, x)") == "4.35.0"
    assert not toolchain.matches_output("lake: command not found")


def test_release_digests_are_paired_with_the_pinned_version():
    # DEBT-8: the digest table is keyed by version, so bumping VERSION without
    # recording the release asset fails loudly instead of building an image that
    # downloads an unverified toolchain.
    assert toolchain.VERSION in toolchain.RELEASE_SHA256
    assert toolchain.DIGESTS == toolchain.RELEASE_SHA256[toolchain.VERSION]
    for arch in ("amd64", "arm64"):
        assert re.fullmatch(r"[0-9a-f]{64}", toolchain.DIGESTS[arch]), arch
    with pytest.raises(KeyError, match="no recorded Lean release digest"):
        toolchain.digests_for("9.9.9")


def test_dockerfile_uses_the_pinned_version_and_digests():
    dockerfile = (ROOT / "deploy/Dockerfile.verifier").read_text(encoding="utf-8")
    assert f"ARG LEAN_VERSION={toolchain.VERSION}" in dockerfile
    assert f"ARG LEAN_SHA256={toolchain.DIGESTS['amd64']}" in dockerfile
    assert f"ARG LEAN_ARM64_SHA256={toolchain.DIGESTS['arm64']}" in dockerfile
    # The digest must be verified on the download path, and an empty digest must
    # abort the build rather than silently skipping verification.
    assert "sha256sum -c" in dockerfile
    assert 'test -n "$checksum"' in dockerfile
    # The image refuses a build context whose lean-toolchain is not the pin.
    assert "leanprover/lean4:v${LEAN_VERSION}" in dockerfile


def test_ci_installs_the_pinned_toolchain():
    workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    assert f"elan toolchain install {toolchain.TOOLCHAIN}" in workflow
    assert toolchain.ELAN_TOOLCHAIN_DIR in workflow


def test_production_and_fixture_code_do_not_hardcode_the_version():
    offenders = []
    candidates = [*sorted((ROOT / "proofmesh").rglob("*.py")), ROOT / "tests/conftest.py"]
    for path in candidates:
        if path.name == "toolchain.py":
            continue
        if toolchain.VERSION in path.read_text(encoding="utf-8"):
            offenders.append(str(path.relative_to(ROOT)))
    assert offenders == []


def test_expected_toolchain_precedence_and_fallbacks():
    assert toolchain.expected(config={}, env={}) == (toolchain.TOOLCHAIN, "default", None)
    env = {toolchain.OVERRIDE_ENV: "leanprover/lean4:v4.40.0"}
    assert toolchain.expected(config={}, env=env) == ("leanprover/lean4:v4.40.0", "env", None)
    # A config file is a deployment-level decision, so it outranks the process env.
    config = {toolchain.CONFIG_KEY: "4.41.0"}
    assert toolchain.expected(config=config, env=env) == ("leanprover/lean4:v4.41.0", "config", None)


def test_expected_toolchain_reports_an_unusable_override():
    spelling, source, problem = toolchain.expected(config={}, env={toolchain.OVERRIDE_ENV: "lean 4.36"})
    assert (spelling, source) == (toolchain.TOOLCHAIN, "default")
    assert problem and toolchain.OVERRIDE_ENV in problem


def test_config_file_accepts_and_validates_the_toolchain_override(tmp_path, monkeypatch):
    config = tmp_path / "verifier.json"
    config.write_text(json.dumps({toolchain.CONFIG_KEY: "leanprover/lean4:v4.40.0"}), encoding="utf-8")
    config.chmod(0o600)
    loaded = local_config.load_verifier_config(config)
    assert loaded[toolchain.CONFIG_KEY] == "leanprover/lean4:v4.40.0"
    config.write_text(json.dumps({toolchain.CONFIG_KEY: "lean4 v4.40"}), encoding="utf-8")
    with pytest.raises(ValueError, match="lean_toolchain"):
        local_config.load_verifier_config(config)


def _project(root, *, pinned, cached):
    project = root / ("pinned" if pinned else "stale")
    project.mkdir(parents=True)
    (project / "lakefile.toml").touch()
    toolchain_body = f"leanprover/lean4:v{toolchain.VERSION}" if pinned else "leanprover/lean4:v4.35.0"
    (project / "lean-toolchain").write_text(toolchain_body + "\n", encoding="utf-8")
    if cached:
        olean = project / ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"
        olean.parent.mkdir(parents=True)
        olean.touch()
    return project


def test_project_rank_prefers_the_pinned_toolchain_over_a_warm_cache(tmp_path):
    pinned = _project(tmp_path, pinned=True, cached=False)
    stale = _project(tmp_path, pinned=False, cached=True)
    assert local_config._project_rank(pinned)[0] is True
    assert local_config._project_rank(stale)[0] is False
    assert max([pinned, stale], key=local_config._project_rank) == pinned


def test_discovery_selects_the_pinned_project_not_the_cached_one(tmp_path):
    # ``cwd`` and ``cwd/lean`` are the first two discovery candidates: the outer
    # project has a warm Mathlib cache but the wrong toolchain, the inner one is
    # pinned and cold. The pinned project must win.
    cwd = tmp_path / "work"
    (cwd / "lean").mkdir(parents=True)
    (cwd / "lakefile.toml").touch()
    (cwd / "lean-toolchain").write_text("leanprover/lean4:v4.35.0\n", encoding="utf-8")
    olean = cwd / ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"
    olean.parent.mkdir(parents=True)
    olean.touch()
    (cwd / "lean" / "lakefile.toml").touch()
    (cwd / "lean" / "lean-toolchain").write_text(f"leanprover/lean4:v{toolchain.VERSION}\n", encoding="utf-8")
    resolved = local_config.discover_local_verifier_env(cwd=cwd, home=tmp_path / "home", env={})
    assert resolved["lean_project"].resolve() == (cwd / "lean").resolve()
