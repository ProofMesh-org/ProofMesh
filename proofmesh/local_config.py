"""Operator configuration and bounded discovery of existing verifier installations."""

import argparse
import json
import math
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

from . import toolchain
from .worker_protocol import MEMORY_TIERS, worker_job_classes


DEFAULT_CONFIG_PATHS = [Path.home() / ".config/proofmesh/verifier.json"]
CACHE_ENV = {"LAKE_ARTIFACT_CACHE": "true", "LAKE_RESTORE_ARTIFACTS": "true"}
TIER_ENV = "PROOFMESH_IMAGE_TIER"
TIERS = ("basic", "heavy")
PATH_KEYS = ("lean_project", "lean_bin", "goldbach_repo", "toolkit_dir")
REPO_MARKERS = ("tools/goldbach.py", ".github/scripts/outside-guard.mjs")
TOOLKIT_MARKERS = ("scripts/check_guards.py",)
PRIVATE_CONFIG_KEYS = {"token", "sandbox_external"}
CONFIG_KEYS = {*PATH_KEYS, "url", "token", "token_env", "worker_id", "backend", "project_dir", "policy",
               "l1_sandbox", "l1_memory_limit", "sandbox_external", "tier",
               "l1_image", "l2_image",
               "max_concurrency", "l1_timeout", "l2_timeout", "poll_wait", "heartbeat_interval",
               "only_own", "selfcheck_interval", "classes", "reserve_short_slot", "build",
               "memory_tier", toolchain.CONFIG_KEY}
# verifier.json conformance (BRK-14): the image is the deployment environment, so
# the digest keys are inert metadata for one release and the renamed keys are
# rejected outright (they have a direct replacement with different semantics).
DEPRECATED_CONFIG_KEYS = {
    "l1_image": "the Worker image is the deployment environment; the value is inert metadata, use tier",
    "l2_image": "the Worker image is the deployment environment; the value is inert metadata, use tier",
}
RETIRED_CONFIG_KEYS = {
    "unsafe_host_l1": "renamed sandbox_external (the outer deployment isolates the Worker)",
    "baseline_policy": "renamed policy",
}


def write_private_json(path, changes):
    write_atomic_json(path, changes)


def atomic_write(path, content, *, replace=True):
    # mkstemp creates a private file. Publish only after writing and closing it.
    fd, temp = tempfile.mkstemp(dir=path.parent, prefix=".proofmesh-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            # os.fchmod is POSIX-only: on Windows the attribute does not exist at all,
            # which made every CLI path raise AttributeError. mkstemp already hands back
            # a 0600 file on POSIX, and Windows has no descriptor-level mode to set, so
            # only tighten where the call exists.
            if hasattr(os, "fchmod"):
                os.fchmod(out.fileno(), 0o600)
            out.write(content)
        if replace:
            os.replace(temp, path)
        else:
            os.link(temp, path)  # Atomic no-clobber, including concurrent invocations.
    finally:
        Path(temp).unlink(missing_ok=True)


def write_atomic_json(path, changes, *, prepare=None):
    temp = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as stream:
            temp = Path(stream.name)
            json.dump(changes, stream, indent=2)
            stream.write("\n")
            stream.flush()
            if prepare is not None:
                prepare(stream.fileno())
            os.fsync(stream.fileno())
        os.replace(temp, path)
    finally:
        if temp is not None:
            temp.unlink(missing_ok=True)


class StaleSetting(ValueError):
    pass


def _check_config_permissions(path, info):
    """Refuse a config another user owns or can replace, from the file up to $HOME.

    Only the file itself has to belong to the current user; ancestor directories just have to be
    free of group/other write access, so a root-owned 0755 directory stays acceptable while a
    group-writable parent that lets an attacker swap the file is still rejected.

    Both the entry path and its resolved target are walked. When the config is a symlink, the
    directory holding the link decides which target is loaded next time, so a group-writable link
    directory is just as dangerous as a group-writable target directory.
    """
    uid = os.getuid()
    if info.st_uid != uid or info.st_mode & 0o022:
        raise PermissionError("verifier config must be owned by the current user and not group/other writable")
    home = Path.home().resolve()
    for start in dict.fromkeys((path, path.resolve())):
        chain = [start, *start.parents]
        chain = chain[:chain.index(home) + 1] if start.is_relative_to(home) else chain[:2]
        for candidate in chain[1:]:
            if candidate.stat().st_mode & 0o022:
                raise PermissionError("verifier config directories up to $HOME must not be group/other writable")


def load_verifier_config(config_path=None, *, auto_discover=True):
    path = config_path if config_path is not None else os.getenv("PROOFMESH_VERIFIER_CONFIG")
    if path is None:
        if not auto_discover:
            return {}
        path = next((p for p in DEFAULT_CONFIG_PATHS if p.is_file()), None)
        if path is None:
            return {}
    path = Path(path).expanduser()
    try:
        with path.open(encoding="utf-8") as stream:
            info = os.fstat(stream.fileno())
            mode = info.st_mode
            if os.name == "posix":
                _check_config_permissions(path, info)
            private = os.name != "posix" or not (mode & 0o077)
            config = json.load(stream)
    except PermissionError as exc:
        raise ValueError(str(exc)) from exc
    except (OSError, ValueError) as exc:
        raise ValueError(f"cannot read verifier JSON config at {path}") from exc
    if not isinstance(config, dict):
        raise ValueError("expected a verifier config object with supported keys")
    retired = sorted(config.keys() & RETIRED_CONFIG_KEYS.keys())
    if retired:
        details = "; ".join(f"{key}: {RETIRED_CONFIG_KEYS[key]}" for key in retired)
        raise ValueError("removed verifier config fields (" + details + ")")
    for key in sorted(config.keys() & DEPRECATED_CONFIG_KEYS.keys()):
        # Accepted for one release: an existing verifier.json must keep starting.
        print(f"proofmesh: deprecation warning: verifier config field {key!r} is ignored: "
              f"{DEPRECATED_CONFIG_KEYS[key]} (removed in the next major release)", file=sys.stderr)
    if config.keys() - CONFIG_KEYS:
        raise ValueError("expected a verifier config object with supported keys")
    if PRIVATE_CONFIG_KEYS & config.keys() and not private:
        raise ValueError("verifier config containing a token or sandbox_external must be private (chmod 600)")
    for key, value in config.items():
        if key in ("max_concurrency", "l1_timeout", "l2_timeout"):
            valid = type(value) is int and value >= 1
        elif key == "selfcheck_interval":
            valid = type(value) in (int, float) and 0 <= value <= 86400
        elif key in ("poll_wait", "heartbeat_interval"):
            valid = type(value) in (int, float) and math.isfinite(value)
            valid = valid and (0 <= value <= 30 if key == "poll_wait" else value > 0)
        elif key in ("only_own", "sandbox_external", "reserve_short_slot", "build"):
            valid = type(value) is bool
        elif key == "classes":
            try:
                config[key] = worker_job_classes(value)
                valid = True
            except ValueError:
                valid = False
        elif key == "memory_tier":
            valid = value in MEMORY_TIERS
        else:
            valid = isinstance(value, str) and bool(value.strip())
        if not valid:
            raise ValueError(f"invalid verifier config field {key}")
    # BRK-6: ``backend`` stays readable for one release so an existing
    # verifier.json still loads, but the key no longer selects the backend.  A
    # ``"mock"`` value is warned about and forced back to Lean by the Worker;
    # ``--dev-mock`` is the only mock switch.
    if "backend" in config and config["backend"] not in ("lean", "mock"):
        raise ValueError("invalid verifier backend")
    if "tier" in config and config["tier"] not in TIERS:
        raise ValueError("invalid verifier tier")
    if "l1_sandbox" in config and config["l1_sandbox"] not in ("auto", "docker", "bwrap", "none"):
        raise ValueError("invalid verifier l1_sandbox")
    if "l1_memory_limit" in config:
        limit = config["l1_memory_limit"]
        if not re.fullmatch(r"[0-9]+[gGmM]", limit) or not limit[:-1].strip("0"):
            raise ValueError("invalid verifier l1_memory_limit")
    if "token_env" in config and not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", config["token_env"]):
        raise ValueError("invalid token_env name")
    if "project_dir" in config:
        alias = config.pop("project_dir")
        if config.setdefault("lean_project", alias) != alias:
            raise ValueError("conflicting lean_project and project_dir")
    # An unparseable ``lean_toolchain`` is not a load error. The environment
    # override is ignored with a warning, so the config field follows the same
    # contract: keep the raw value, let ``toolchain.expected`` fall through to the
    # next source and report the typo. Failing here used to abort the whole
    # doctor with no detail while ``PROOFMESH_LEAN_TOOLCHAIN`` only warned, and
    # it made the config tolerance branch in ``toolchain.expected`` unreachable.
    for key in PATH_KEYS:
        if key in config:
            config[key] = str((path.parent / Path(config[key]).expanduser()).resolve())
    return config


def mathlib_cache(project):
    for build in (project / ".lake/packages/mathlib", project):
        candidate = build / ".lake/build/lib/lean/Mathlib.olean"
        if candidate.is_file():
            return candidate


def is_lean_project(path):
    return any((path / marker).is_file() for marker in ("lakefile.lean", "lakefile.toml"))


def find_lake_in_dir(directory):
    if directory is None:
        return None
    directory = Path(directory)
    names = ("lake.exe", "lake.cmd", "lake.bat", "lake") if sys.platform == "win32" else ("lake",)
    for name in names:
        candidate = directory / name
        if candidate.is_file() and (sys.platform == "win32" or os.access(candidate, os.X_OK)):
            return str(candidate)
    return None


def _project_rank(project, expected_toolchain=toolchain.TOOLCHAIN):
    """Rank candidate Lean projects, pinned toolchain first.

    A project built with another toolchain cannot be used for the team's L1
    checks even when its Mathlib cache is warm, so the pin outranks the cache.
    The previous order keyed the cache first, which could pick a stale project
    over a correctly pinned one.
    """
    try:
        pinned = toolchain.normalize((project / "lean-toolchain").read_text(encoding="utf-8")) == expected_toolchain
    except (OSError, UnicodeError):
        pinned = False
    return (pinned, bool(mathlib_cache(project)))


def discover_local_verifier_env(*, lean_project=None, lean_bin=None, goldbach_repo=None, toolkit_dir=None,
                                cwd=None, home=None, env=None, auto_discover=True, expected_toolchain=None):
    cwd = Path.cwd() if cwd is None else Path(cwd).resolve()
    home = Path.home() if home is None else Path(home).resolve()
    env = os.environ if env is None else env
    paths = {}
    sources = {}

    def select(key, explicit, *variables):
        value = explicit
        source = "cli"
        if value is None:
            value = next((env[name] for name in variables if env.get(name)), None)
            source = "env" if value else "none"
        paths[key] = (cwd / Path(value).expanduser()).resolve() if value is not None else None
        sources[key] = source

    select("goldbach_repo", goldbach_repo, "PROOFMESH_GOLDBACH_REPO", "GOLDBACH_REPO")
    select("lean_project", lean_project, "PROOFMESH_LEAN_PROJECT")
    select("lean_bin", lean_bin, "PROOFMESH_LEAN_BIN")
    select("toolkit_dir", toolkit_dir, "PROOFMESH_TOOLKIT_DIR")
    if auto_discover:
        # One resolved expectation drives every automatic choice below: ranking the
        # candidate projects *and* picking the elan bin directory. Using the pinned
        # default for the bin while the doctor checks an override would make the
        # Host compile with one toolchain and report against another.
        effective_toolchain = expected_toolchain
        if effective_toolchain is None:
            effective_toolchain = toolchain.expected(env=env)[0]
        trees = [parent / name for parent in (home, cwd.parent) for name in ("goldbach", "goldbach-proofs")]
        if paths["goldbach_repo"] is None:
            paths["goldbach_repo"] = next((d for d in (cwd, cwd.parent, *trees)
                                           if all((d / m).is_file() for m in REPO_MARKERS)), None)
        if paths["lean_project"] is None:
            # The ranking pin must be the one the deployment actually checks
            # against (config > env > default); ``resolve_local_paths`` passes the
            # value the doctor reports so discovery and the compiler cannot
            # disagree about which project is usable.
            ranking_pin = effective_toolchain
            candidates = [cwd, cwd / "lean", *(tree / "lean" for tree in trees)]
            if paths["goldbach_repo"]:
                candidates.insert(0, paths["goldbach_repo"] / "lean")
            paths["lean_project"] = max((d for d in dict.fromkeys(candidates) if is_lean_project(d)),
                                        key=lambda project: _project_rank(project, ranking_pin),
                                        default=None)
        if paths["toolkit_dir"] is None:
            candidates = (d / "goldbach-grh-circle-toolkit" for d in (home, cwd.parent, cwd))
            paths["toolkit_dir"] = next((d for d in candidates if (d / TOOLKIT_MARKERS[0]).is_file()), None)
        if paths["lean_bin"] is None:
            pinned = toolchain.pinned_bin_dir(home, effective_toolchain)
            if find_lake_in_dir(pinned):
                paths["lean_bin"] = pinned
            else:
                lake = shutil.which("lake", path=env.get("PATH", os.defpath))
                shim = home / ".elan/bin"
                if lake:
                    paths["lean_bin"] = Path(lake).absolute().parent
                elif find_lake_in_dir(shim):
                    paths["lean_bin"] = shim
        for key, path in paths.items():
            if path is not None and sources[key] == "none":
                sources[key] = "auto"
    project = paths["lean_project"]
    return {**paths, "sources": sources, "mathlib_cache": mathlib_cache(project) if project else None}


def add_local_options(parser, *, images=True):
    """Add shared discovery options.

    ``images`` stays enabled for the legacy operator surfaces that still choose a
    container image; the Worker drops the image options because its own image is
    the deployment environment.
    """
    parser.add_argument("--config", type=Path)
    parser.add_argument("--no-auto-discover", action="store_true")
    parser.add_argument("--lean-project", "--project-dir", type=Path)
    parser.add_argument("--lean-bin", type=Path)
    if images:
        parser.add_argument("--l2-image")
    parser.add_argument("--goldbach-repo", type=Path)
    parser.add_argument("--toolkit-dir", type=Path)


def resolve_local_paths(args, config, *, expected_toolchain=None):
    """Resolve operator paths, ranking Lean projects by the deployment's pin.

    The discovery step decides which project the L1 compiler will use, so it has
    to rank candidates against the same expected toolchain the doctor reports.
    Ranking by the env/default pin here while the doctor honours the config pin
    selected a project the doctor then rejected (the config field was silently
    ignored until after discovery).

    ``doctor`` resolves the expectation once and passes it in, so discovery and
    the check report share one value. Other callers (``serve``, the Worker) get
    the same config-aware resolution by default.
    """
    explicit = {key: getattr(args, key, None) for key in PATH_KEYS}
    if expected_toolchain is None:
        expected_toolchain = toolchain.expected(config=config)[0]
    paths = discover_local_verifier_env(**{key: value or config.get(key) for key, value in explicit.items()},
                                        auto_discover=not args.no_auto_discover,
                                        expected_toolchain=expected_toolchain)
    for key, value in explicit.items():
        if value is None and key in config:
            paths["sources"][key] = "config"
    return paths


def add_l1_options(parser, *, images=True, external="unsafe-host-l1"):
    """Add the L1 sandbox options.

    The Worker passes ``images=False, external="sandbox-external"``: its image is
    the sandbox and the outer deployment is what isolates it (BRK-1/BRK-7).  The
    remaining operator surfaces keep the historical spelling until they migrate.
    """
    parser.add_argument("--l1-sandbox", choices=("auto", "docker", "bwrap", "none"))
    if images:
        parser.add_argument("--l1-image")
    parser.add_argument("--l1-memory-limit")
    parser.add_argument("--" + external, action=argparse.BooleanOptionalAction, default=None)


def _absolute_path_entries(raw, sep=None):
    """Return absolute, non-current directory entries from a PATH-like value.

    Entries are stripped of surrounding whitespace and matching quotes;
    relative paths, current-directory lookups, and paths containing NUL bytes
    are ignored. Duplicates are compared with ``os.path.normcase`` so Windows
    paths differing only by case collapse.
    """
    dirs = []
    seen = set()
    cwd = os.path.normcase(os.path.abspath(os.getcwd()))
    for raw in raw.split(os.pathsep if sep is None else sep):
        entry = raw.strip()
        if len(entry) >= 2 and entry[0] == entry[-1] and entry[0] in "\"'":
            entry = entry[1:-1].strip()
        if not entry or "\x00" in entry or not Path(entry).is_absolute():
            continue
        absolute = os.path.normpath(os.path.abspath(entry))
        key = os.path.normcase(absolute)
        if key == cwd or key in seen:
            continue
        seen.add(key)
        dirs.append(entry)
    return dirs


def extra_lean_path_dirs(host, sep=None):
    """Operator-provided extra tool directories, sanitized for child PATHs."""
    return _absolute_path_entries(host.get("PROOFMESH_EXTRA_PATH", ""), sep)


def _is_windows():
    """Return whether the verifier host is Windows.

    Kept behind a small helper so tests can exercise the Windows environment
    branch without mutating the process-wide ``os.name`` attribute.
    """
    return os.name == "nt"


def _find_executable(name, dirs, pathext=None):
    """Find an executable in explicitly trusted, absolute PATH entries."""
    if not dirs:
        return None
    if os.name == "nt":
        extensions = (pathext or os.environ.get("PATHEXT") or ".COM;.EXE;.BAT;.CMD").split(os.pathsep)
        for directory in dirs:
            for extension in extensions:
                extension = extension.strip()
                if not extension:
                    continue
                candidate = Path(directory) / (name + extension)
                if candidate.is_file() and os.access(candidate, os.X_OK):
                    return str(candidate)
        return None
    return shutil.which(name, path=os.pathsep.join(dirs))


def build_lean_env(lean_bin=None, *, base_env=None, temp_home=None, include_git=False,
                   include_extra=False):
    host = os.environ if base_env is None else base_env
    home = str(temp_home or tempfile.gettempdir())
    env = dict(CACHE_ENV, HOME=home)
    if _is_windows():
        root = host.get("SYSTEMROOT") or host.get("WINDIR") or r"C:\Windows"
        system = os.path.join(root, "System32")
        dirs = [system, root]
        env.update(USERPROFILE=home, TEMP=home, TMP=home, SYSTEMROOT=root, WINDIR=root,
                   COMSPEC=os.path.join(system, "cmd.exe"), PATHEXT=host.get("PATHEXT", ".COM;.EXE;.BAT;.CMD"))
    else:
        dirs = host.get("PROOFMESH_SAFE_PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin").split(os.pathsep)
        env.update(TMPDIR=home, LANG="C.UTF-8", LC_ALL="C.UTF-8")
    search_dirs = _absolute_path_entries(host.get("PATH", ""))
    if lean_bin is None:
        lake = _find_executable("lake", search_dirs, env.get("PATHEXT"))
        if lake and str(Path(lake).absolute().parent) not in dirs:
            lean_bin = Path(lake).absolute().parent
    # `lake env lean` resolves project dependencies through git; on Windows the
    # minimal PATH built above never contains it, so verify locally only works
    # when git is discoverable from the host PATH.
    if include_git or _is_windows():
        git = _find_executable("git", search_dirs, env.get("PATHEXT"))
        if git:
            executable = Path(git)
            if executable.is_absolute() and executable.is_file() and os.access(executable, os.X_OK):
                git_dir = str(executable.absolute().parent)
                if all(os.path.normcase(git_dir) != os.path.normcase(entry) for entry in dirs):
                    dirs.append(git_dir)
    if include_extra:
        existing = {os.path.normcase(d) for d in dirs}
        for extra in extra_lean_path_dirs(host):
            if os.path.normcase(extra) not in existing:
                dirs.append(extra)
                existing.add(os.path.normcase(extra))
    if lean_bin:
        dirs.insert(0, str(lean_bin))
    env["PATH"] = os.pathsep.join(dict.fromkeys(d for d in dirs if d))
    return env
