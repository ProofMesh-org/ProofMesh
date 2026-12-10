"""Keep the pinned Lean toolchain in one place, and rank projects by it.

``proofmesh.toolchain`` owns the pin; this module proves that the declarative
copies (verifier Dockerfile, CI workflow) follow it, that the release digest is
paired with the version (DEBT-8), and that a version bump without recorded
digests fails one named test instead of breaking the import of the whole package.
``tests/test_v21_local_verifier_and_config.py`` covers the config/env resolution
and the discovery ranking that consumes :func:`toolchain.expected`.
"""

import re
from pathlib import Path

import pytest

from proofmesh import local_config, toolchain

ROOT = Path(__file__).resolve().parent.parent

#: A YAML comment: ``#`` at line start or after whitespace.
YAML_COMMENT = re.compile(r"(?:^|\s)#.*$")


def _yaml_prose(text):
    """YAML lines that actually run, without the comments recording history."""
    lines = (line for line in text.splitlines() if not line.lstrip().startswith("#"))
    return "\n".join(YAML_COMMENT.sub("", line) for line in lines)


def _without_pinned_spellings(text):
    """Drop the two declarative pin spellings a workflow has to carry verbatim."""
    return text.replace(toolchain.TOOLCHAIN, "").replace(toolchain.ELAN_TOOLCHAIN_DIR, "")


def test_pin_is_a_consistent_toolchain_spelling():
    assert toolchain.TOOLCHAIN == f"leanprover/lean4:v{toolchain.VERSION}"
    assert toolchain.ELAN_TOOLCHAIN_DIR == f"leanprover--lean4---v{toolchain.VERSION}"
    assert toolchain.matches(f"leanprover/lean4:v{toolchain.VERSION}")
    assert toolchain.matches(toolchain.VERSION) and toolchain.matches(f"v{toolchain.VERSION}")
    assert not toolchain.matches("leanprover/lean4:v4.35.0")
    assert toolchain.normalize("not a toolchain") is None


def test_normalize_rejects_a_foreign_package_instead_of_rewriting_it():
    # Accepting any ``owner/repo`` spelling silently turned ``foo/bar:v4.40.0``
    # (a typo, or a fork spelling) into the pin the project checks against.
    assert toolchain.normalize("leanprover/lean4:v4.40.0") == "leanprover/lean4:v4.40.0"
    assert toolchain.normalize("leanprover/lean4:4.40.0") == "leanprover/lean4:v4.40.0"
    assert toolchain.normalize("foo/bar:v4.40.0") is None
    assert toolchain.normalize("leanprover/lean3:v4.40.0") is None
    assert toolchain.normalize("leanprover/lean4:v4.40.0 ") == "leanprover/lean4:v4.40.0"


def test_lean_version_output_is_parsed_against_the_pin():
    output = f"Lean (version {toolchain.VERSION}, arm64-apple-darwin, commit deadbeef)"
    assert toolchain.version_in(output) == toolchain.VERSION
    assert toolchain.matches_output(output)
    assert toolchain.version_in("Lean (version 4.35.0, x)") == "4.35.0"
    assert not toolchain.matches_output("lake: command not found")


def test_release_digests_are_paired_with_the_pinned_version():
    # DEBT-8: the digest table is keyed by version, so bumping VERSION without
    # recording the release asset is caught here. This used to be an import-time
    # KeyError, which meant ``pytest tests/test_toolchain.py`` could not even
    # collect; the message below names the version and the table to complete.
    assert toolchain.VERSION in toolchain.RELEASE_SHA256, (
        f"proofmesh/toolchain.py has no RELEASE_SHA256 entry for {toolchain.VERSION}: record the "
        f"published lean-{toolchain.VERSION}-<variant>.tar.zst sha256 digests for amd64 and arm64 "
        "in the same change that bumps VERSION (DEBT-8)")
    digests = toolchain.DIGESTS
    assert digests == toolchain.RELEASE_SHA256[toolchain.VERSION]
    for arch in ("amd64", "arm64"):
        assert re.fullmatch(r"[0-9a-f]{64}", digests[arch]), arch
    with pytest.raises(KeyError, match="no recorded Lean release digest"):
        toolchain.digests_for("9.9.9")


def test_digests_are_resolved_lazily_not_at_import_time(monkeypatch):
    # The lookup must stay out of module import: a bumped VERSION with no recorded
    # asset still has to import, collect and fail in the named test above instead
    # of making ``import proofmesh`` (and ``python -m proofmesh.cli --help``) die.
    assert "DIGESTS" not in vars(toolchain)
    monkeypatch.setattr(toolchain, "VERSION", "0.0.1-unrecorded")
    with pytest.raises(KeyError, match="no recorded Lean release digest for 0.0.1-unrecorded"):
        toolchain.DIGESTS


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
    # The job installs the pin through elan's official, pinned release instead of
    # the distribution package, so it must pass the pin to elan-init and check it
    # afterwards; elan itself is pinned as well so a runner image change cannot
    # move the toolchain under us.
    assert f"--default-toolchain {toolchain.TOOLCHAIN}" in workflow
    assert f'grep -q "{toolchain.TOOLCHAIN}"' in workflow
    assert "ELAN_VERSION: v" in workflow
    assert "elan-x86_64-unknown-linux-gnu.tar.gz" in workflow


def test_ci_names_the_pinned_toolchain_without_copying_the_version():
    # The workflow has to spell the pin out to install it, so remove those two
    # declarative spellings and scan the rest of the running text: a step name
    # like "Install Lean 4.36.0" was a third copy of the version that no test
    # otherwise kept honest.
    workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    prose = _without_pinned_spellings(_yaml_prose(workflow))
    assert toolchain.VERSION not in prose, (
        "ci.yml repeats the Lean version outside the pinned spellings; name the pin "
        f"({toolchain.TOOLCHAIN}) or drop the version from the text")


def test_ci_version_scan_ignores_history_but_catches_prose():
    # The comment check is what keeps this guard usable: a comment may record an
    # older release without installing it, while a step name copies the version.
    history = _yaml_prose(f"# earlier runs installed Lean {toolchain.VERSION}\n- run: echo ok\n")
    assert toolchain.VERSION not in _without_pinned_spellings(history)
    prose = _yaml_prose(f"      - name: Install Lean {toolchain.VERSION}\n")
    assert toolchain.VERSION in _without_pinned_spellings(prose)
    permitted = _without_pinned_spellings(
        f"run: elan toolchain install {toolchain.TOOLCHAIN}\n"
        f'run: "$HOME/.elan/toolchains/{toolchain.ELAN_TOOLCHAIN_DIR}/bin/lean" --version\n')
    assert toolchain.VERSION not in permitted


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


def test_expected_toolchain_ignores_an_invalid_config_value_and_uses_the_next_source():
    # The config field follows the environment contract: the bad value is named
    # and skipped instead of aborting the doctor, so the remaining sources still
    # decide the expectation. (The loader used to reject the value outright, which
    # made this branch unreachable; see the config tests in test_v21.)
    spelling, source, problem = toolchain.expected(config={toolchain.CONFIG_KEY: "not a toolchain"}, env={})
    assert (spelling, source) == (toolchain.TOOLCHAIN, "default")
    assert problem and toolchain.CONFIG_KEY in problem and "not a toolchain" in problem
    env = {toolchain.OVERRIDE_ENV: "4.40.0"}
    spelling, source, problem = toolchain.expected(config={toolchain.CONFIG_KEY: "foo/bar:v4.40.0"}, env=env)
    assert (spelling, source) == ("leanprover/lean4:v4.40.0", "env")
    assert problem and toolchain.CONFIG_KEY in problem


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


def test_elan_directory_follows_the_expected_toolchain(tmp_path):
    # An override installs under its own elan directory; deriving only the pinned
    # one made discovery choose the default ``lake`` while the doctor checked the
    # override.
    assert toolchain.elan_dir_name() == toolchain.ELAN_TOOLCHAIN_DIR
    assert toolchain.elan_dir_name("leanprover/lean4:v4.40.0") == "leanprover--lean4---v4.40.0"
    # An unparseable spelling must fall back to the pin instead of inventing a path.
    assert toolchain.elan_dir_name("not a toolchain") == toolchain.ELAN_TOOLCHAIN_DIR
    override = tmp_path / ".elan" / "toolchains" / "leanprover--lean4---v4.40.0" / "bin"
    assert toolchain.pinned_bin_dir(tmp_path, "leanprover/lean4:v4.40.0") == override
    assert toolchain.pinned_bin_dir(tmp_path) == tmp_path / ".elan" / "toolchains" / toolchain.ELAN_TOOLCHAIN_DIR / "bin"


def _install_toolchain(home, version):
    binary = home / ".elan" / "toolchains" / f"leanprover--lean4---v{version}" / "bin" / "lake"
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    binary.chmod(0o755)
    return binary.parent


def test_discovery_uses_the_bin_directory_of_the_expected_toolchain(tmp_path):
    """The same resolved pin must pick the compiler directory, not only the project."""
    home = tmp_path / "home"
    pinned_bin = _install_toolchain(home, toolchain.VERSION)
    override_bin = _install_toolchain(home, "4.40.0")
    cwd = tmp_path / "work"
    cwd.mkdir()

    default = local_config.discover_local_verifier_env(cwd=cwd, home=home, env={})
    assert default["lean_bin"].resolve() == pinned_bin.resolve()

    via_argument = local_config.discover_local_verifier_env(
        cwd=cwd, home=home, env={}, expected_toolchain="leanprover/lean4:v4.40.0")
    assert via_argument["lean_bin"].resolve() == override_bin.resolve()

    # The environment override has to reach the compiler choice as well.
    via_environment = local_config.discover_local_verifier_env(
        cwd=cwd, home=home, env={toolchain.OVERRIDE_ENV: "leanprover/lean4:v4.40.0"})
    assert via_environment["lean_bin"].resolve() == override_bin.resolve()

