"""Single source of truth for the pinned Lean toolchain.

The version used to be hand-copied into the doctor check, local discovery, the
verifier Dockerfile, CI and the test fixtures. Production code now imports it
from here, and ``tests/test_toolchain.py`` pins the declarative copies
(``deploy/Dockerfile.verifier``, ``.github/workflows/ci.yml``) to these
constants, so bumping ``VERSION`` either follows everywhere or turns the suite
red.

Expected toolchain resolution (see :func:`expected`):

1. the verifier config file's ``lean_toolchain`` field;
2. ``PROOFMESH_LEAN_TOOLCHAIN``;
3. the pinned default in this module.
"""

from __future__ import annotations

import os
import re
from pathlib import Path

VERSION = "4.36.0"
LEAN_PACKAGE = "leanprover/lean4"
#: Canonical ``lean-toolchain`` spelling for the pinned release.
TOOLCHAIN = f"{LEAN_PACKAGE}:v{VERSION}"
#: elan's mangled directory name: ``leanprover--lean4---v4.36.0``.
ELAN_TOOLCHAIN_DIR = f"{LEAN_PACKAGE.replace('/', '--')}---v{VERSION}"
#: Environment variable that overrides the expectation for one process.
OVERRIDE_ENV = "PROOFMESH_LEAN_TOOLCHAIN"
#: Verifier-config field that overrides the expectation for one deployment.
CONFIG_KEY = "lean_toolchain"

#: SHA256 of ``lean-<version>-<variant>.tar.zst`` per architecture, keyed by
#: version. Keeping the digests inside a version-keyed table means bumping
#: ``VERSION`` without recording the new release asset fails at import time
#: instead of building an image that pulls an unverified toolchain.
RELEASE_SHA256 = {
    "4.36.0": {
        "amd64": "2b7ab1ed8b92d2e6abfaf41344823b510064dbc9c0260cac73eb496ab2dea6eb",
        "arm64": "35471998152191ef809418ce5bf61f8fc5f209e5e3be05b48bdc4949fdb3e726",
    },
}

def digests_for(version):
    """Release digests for ``version``, refusing a version without a recorded asset."""
    try:
        return RELEASE_SHA256[version]
    except KeyError:
        raise KeyError(
            f"no recorded Lean release digest for {version}; "
            "record the published lean-<version>-<variant>.tar.zst digests in RELEASE_SHA256 "
            "in the same change that bumps VERSION"
        ) from None


#: Digests for the pinned release per architecture. Importing the module fails
#: loudly when VERSION was bumped without recording the release asset (DEBT-8).
DIGESTS = digests_for(VERSION)

_SPELLING = re.compile(
    r"(?:(?P<package>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+):)?v?"
    r"(?P<version>\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.]+)?)"
)
_VERSION_OUTPUT = re.compile(r"\bversion\s+(?P<version>\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.]+)?)")


def normalize(spelling):
    """Return the canonical ``leanprover/lean4:vX.Y.Z`` form, or ``None``.

    Accepts what a ``lean-toolchain`` file, a config field or an environment
    override may carry: ``leanprover/lean4:v4.36.0``, ``leanprover/lean4:4.36.0``,
    ``v4.36.0`` or ``4.36.0``.
    """
    if not isinstance(spelling, str):
        return None
    match = _SPELLING.fullmatch(spelling.strip())
    return f"{LEAN_PACKAGE}:v{match['version']}" if match else None


def version(spelling):
    """Version part of a toolchain spelling, or ``None`` when unparseable."""
    canonical = normalize(spelling)
    return canonical.split(":v", 1)[1] if canonical else None


def matches(text):
    """True when a ``lean-toolchain`` file body pins the expected toolchain."""
    return normalize(text) == TOOLCHAIN


def version_in(lean_output):
    """Extract the version from ``lean --version`` output (``None`` if unclear)."""
    if not isinstance(lean_output, str):
        return None
    match = _VERSION_OUTPUT.search(lean_output)
    return match["version"] if match else None


def matches_output(lean_output):
    """True when ``lean --version`` output reports the pinned release."""
    return version_in(lean_output) == VERSION


def expected(*, config=None, env=None):
    """Resolve the expected toolchain as ``(spelling, source, problem)``.

    ``source`` is ``"config"``, ``"env"`` or ``"default"``. An unusable override
    is ignored (the next source wins) and reported through ``problem`` so the
    doctor can surface the typo instead of silently pretending it was applied.
    """
    environment = os.environ if env is None else env
    config = config or {}
    problem = None
    for source, raw in (("config", config.get(CONFIG_KEY)), ("env", environment.get(OVERRIDE_ENV))):
        if not raw:
            continue
        canonical = normalize(raw)
        if canonical is not None:
            return canonical, source, problem
        label = CONFIG_KEY if source == "config" else OVERRIDE_ENV
        problem = f"ignoring invalid {label}={raw!r}; expected a toolchain like {TOOLCHAIN}"
    return TOOLCHAIN, "default", problem


def toolchain_dir(home=None):
    """Directory elan installs the pinned toolchain into."""
    root = Path.home() if home is None else Path(home)
    return root / ".elan" / "toolchains" / ELAN_TOOLCHAIN_DIR


def pinned_bin_dir(home=None):
    """``bin`` directory of the pinned elan toolchain."""
    return toolchain_dir(home) / "bin"
