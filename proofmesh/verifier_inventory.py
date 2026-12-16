"""Lean module inventory scanning in the Worker's own project.

This module owns the subprocess half of the verifier module metadata: it scans
the Lake tree in place, because the container the Worker runs in *is* the
verifier environment.  Host code that only needs module metadata must import
:mod:`proofmesh.verifier_modules` instead.
"""

import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from functools import lru_cache
from pathlib import Path, PurePosixPath

from .verifier import build_l1_bwrap_command, run_compiler
from .verifier_modules import MODULE_NAME, lake_metadata, module_build_digest, module_inventory


SCAN_TIMEOUT = 10
FULL_INVENTORY_TIMEOUT = 120
MAX_SCAN_OUTPUT_BYTES = 16 * 1024 * 1024
LAKE_SCAN = r"""
set -efu
printf '\0'
IFS=:
search_path=${LEAN_PATH:-}
if [ -n "${LEAN_SYSROOT:-}" ]; then
    toolchain_lib=$LEAN_SYSROOT/lib/lean
    case ":$search_path:" in
        *":$toolchain_lib:"*) ;;
        *) search_path=$search_path:$toolchain_lib ;;
    esac
fi
for library in $search_path; do
    if [ -d "$library" ]; then
        # find detects directory loops. Keep results from the branches it can traverse.
        # Print paths as well as checksums: unreadable artifacts must not take their identity
        # from a shadowed module later in LEAN_PATH. A blank record separates library roots.
        (
            cd "$library"
            artifacts() {
                find -L . -path ./Mathlib -prune -o -type f \
                    \( -name '*.olean' -o -name '*.olean.private' -o -name '*.olean.server' -o -name '*.ir' \) "$@"
            }
            if [ "${1:-}" = "--stamp" ]; then
                artifacts -printf '%D:%i:%s:%T@:%C@ %p\0'
            elif [ "$#" -gt 0 ]; then
                for stem do
                    for file in "./$stem.olean" "./$stem.olean.private" "./$stem.olean.server" "./$stem.ir"; do
                        if [ -f "$file" ]; then
                            printf '%s\0' "$file"
                            sha256sum -bz -- "$file" || :
                        fi
                    done
                done
            else
                artifacts -print0 || :
                artifacts -exec sha256sum -bz -- {} +
            fi
        ) 2>/dev/null || :
        printf '\0'
    fi
done
"""
IMAGE_SCAN = rf"""
set -eu
cat lean-toolchain 2>/dev/null || true
printf '\0'
cat lake-manifest.json 2>/dev/null || true
printf '\0'
exec lake env sh -c {shlex.quote(LAKE_SCAN)}
"""


def _installed_libraries(project, lean_bin):
    with tempfile.TemporaryDirectory() as home, tempfile.TemporaryFile() as output:
        status, _ = run_compiler(["lake", "env"], output=output, cwd=project,
                                 timeout=SCAN_TIMEOUT, local=True, lean_bin=lean_bin, temp_home=home,
                                 max_output_bytes=MAX_SCAN_OUTPUT_BYTES + 1)
        if status:
            raise ValueError("could not read the local Lake library search path")
        if output.seek(0, os.SEEK_END) > MAX_SCAN_OUTPUT_BYTES:
            raise ScanOutputTooLarge("Lake library search path exceeded its output limit")
        output.seek(0)
        settings = {}
        for line in output:
            name, separator, value = line.decode("utf-8", errors="replace").rstrip("\r\n").partition("=")
            if separator and name in {"LEAN_PATH", "LEAN_SYSROOT"}:
                settings[name] = value
    if "LEAN_PATH" not in settings:
        raise ValueError("missing LEAN_PATH in Lake output")
    libraries = [(project / path).resolve() for path in settings["LEAN_PATH"].split(os.pathsep) if path]
    if settings.get("LEAN_SYSROOT"):
        libraries.append((project / settings["LEAN_SYSROOT"] / "lib/lean").resolve())
    return list(dict.fromkeys(libraries))


def _scanned_modules(output):
    _, marker, paths = output.partition("\0")
    if not marker:
        raise ValueError("missing module inventory in Lake output")
    builds = {}
    mathlib_available = False
    for library in paths.split("\0\0"):
        # Lean resolves each module from the first library containing its .olean.
        checksums = {}
        for record in library.split("\0"):
            if record.startswith("./"):
                checksums.setdefault(record, None)
            elif re.fullmatch(r"[a-f0-9]{64} \*\./.*", record, flags=re.DOTALL):
                checksums[record[66:]] = record[:64]
        mathlib_available |= "./Mathlib.olean" in checksums
        for file in checksums:
            if not file.endswith(".olean"):
                continue
            names = module_inventory([PurePosixPath(file)])
            if not names or names[0] in builds:
                continue
            stem = file.removesuffix(".olean")
            hashes = [(suffix, checksums[stem + suffix]) for suffix in (".olean", ".olean.private", ".olean.server", ".ir")
                      if stem + suffix in checksums]
            builds[names[0]] = (module_build_digest(hashes)
                                if all(digest for _, digest in hashes) else None)
    inventory = dict(modules=sorted(builds),
                     module_builds=sorted(f"{name}@{digest}" for name, digest in builds.items() if digest))
    if mathlib_available:
        inventory["mathlib_available"] = True
    return inventory


def _sandbox_scan(project, verifier, *options):
    timeout = SCAN_TIMEOUT if options else FULL_INVENTORY_TIMEOUT
    command = build_l1_bwrap_command(None, lean_bin=verifier.lean_bin, project_dir=project,
                                     memory=verifier.l1_memory_limit, pids_limit=verifier.l1_pids_limit,
                                     cpus=verifier.l1_cpus, use_systemd_scope=verifier.use_systemd_scope,
                                     timeout=timeout, lake_args=("sh", "-c", LAKE_SCAN, "sh", *options))
    with tempfile.TemporaryFile() as output:
        status, _ = run_compiler(command, output=output, cwd=project, timeout=timeout + 6, local=True,
                                 lean_bin=verifier.lean_bin, max_output_bytes=MAX_SCAN_OUTPUT_BYTES + 1)
        if status:
            raise ValueError("could not scan Lake libraries in the verifier sandbox")
        output.seek(0)
        return _read_scan_output(output)


def _container_scan(project, verifier, *options):
    # Match the in-place compiler's Lake project, executable and isolated HOME.
    timeout = SCAN_TIMEOUT if options else FULL_INVENTORY_TIMEOUT
    command = ["lake", "env", "sh", "-c", LAKE_SCAN, "sh", *options]
    with tempfile.TemporaryDirectory() as home, tempfile.TemporaryFile() as output:
        status, _ = run_compiler(command, output=output, cwd=project, timeout=timeout, local=True,
                                 lean_bin=verifier.lean_bin, temp_home=home,
                                 max_output_bytes=MAX_SCAN_OUTPUT_BYTES + 1)
        if status:
            raise ValueError("could not scan Lake libraries in the verifier container")
        output.seek(0)
        return _read_scan_output(output)


@lru_cache(maxsize=4)
def _full_inventory(scan, project, verifier, stamp):
    # Heartbeats repeat frequently. Rehash the installed artifacts when any file changes.
    return _scanned_modules(scan(project, verifier).decode("utf-8", errors="replace"))


def _library_modules(library):
    pending = [(library, frozenset())]
    while pending:
        directory, ancestors = pending.pop()
        try:
            info = directory.stat()
            identity = (info.st_dev, info.st_ino)
            if identity in ancestors:
                continue
            with os.scandir(directory) as scan:
                entries = list(scan)
        except OSError:
            continue
        # Distinct links to the same library can expose different module prefixes.
        ancestors = ancestors | {identity}
        for entry in entries:
            path = directory / entry.name
            try:
                if entry.is_dir():
                    if directory != library or entry.name != "Mathlib":
                        pending.append((path, ancestors))
                elif path.suffix == ".olean" and entry.is_file():
                    yield path.relative_to(library)
            except OSError:
                continue


def project_inventory(project_dir, *, verifier=None, required_modules=None):
    if verifier is None:
        return _project_inventory(project_dir, verifier, required_modules)
    with verifier.workspace_lock.read():
        return _project_inventory(project_dir, verifier, required_modules)


def _project_inventory(project_dir, verifier, required_modules):
    project = Path(project_dir or ".").resolve()

    def read(name):
        try:
            return (project / name).read_text(encoding="utf-8")
        except (OSError, UnicodeError):
            return ""

    if required_modules is not None and not required_modules:
        return lake_metadata(read)
    scan, scan_project = None, project
    if verifier is not None and verifier.active_sandbox == "bwrap":
        scan, scan_project = _sandbox_scan, project if project_dir else None
    elif (sys.platform.startswith("linux") and verifier is not None and verifier.active_sandbox == "none"
          and getattr(verifier, "unsafe_host_l1", False) and verifier.backend == "lean"):
        scan = _container_scan
    if scan is not None:
        if required_modules is None:
            stamp = scan(scan_project, verifier, "--stamp").partition(b"\0")[2]
            if stamp.strip(b"\0"):
                inventory = _full_inventory(scan, scan_project, verifier, hashlib.sha256(stamp).digest())
            else:
                inventory = _scanned_modules(scan(scan_project, verifier).decode("utf-8", errors="replace"))
        else:
            # Always rehash the selected artifacts in the compiler's environment before use.
            stems = []
            for name in required_modules:
                if not isinstance(name, str) or not MODULE_NAME.fullmatch(name):
                    raise ValueError("invalid module name in verifier inventory request")
                stems.append(name.replace(".", "/"))
            output = scan(scan_project, verifier, *stems)
            inventory = _scanned_modules(output.decode("utf-8", errors="replace"))
    else:
        libraries = _installed_libraries(project, verifier.lean_bin if verifier is not None else None)
        modules = module_inventory(path for library in libraries for path in _library_modules(library))
        inventory = dict(modules=modules)
        if any((library / "Mathlib.olean").is_file() for library in libraries):
            inventory["mathlib_available"] = True
    return dict(**inventory, **lake_metadata(read))


class ScanOutputTooLarge(ValueError):
    pass


def _read_scan_output(stream):
    output = bytearray()
    while chunk := stream.read1(min(64 * 1024, MAX_SCAN_OUTPUT_BYTES + 1 - len(output))):
        output.extend(chunk)
        if len(output) > MAX_SCAN_OUTPUT_BYTES:
            raise ScanOutputTooLarge("verifier module scan exceeded its output limit")
    return output


def local_inventory(verifier, required_modules=None):
    """Inventory the Worker's own Lean project; the container is the environment."""
    project = verifier.project_dir if getattr(verifier, "project_dir", None) else None
    return project_inventory(project, verifier=verifier, required_modules=required_modules)


def local_environment_id(verifier, required_modules=None):
    """Stable identity of the local Lean workspace, replacing a sibling image digest.

    Returns a ``sha256:<hex>`` value so the existing capability fields and their
    validation keep working while the identity now describes the workspace itself.
    """
    return inventory_environment_id(local_inventory(verifier, required_modules))


def inventory_environment_id(inventory):
    identity = [inventory.get("toolchain"), inventory.get("mathlib_rev"),
                inventory.get("module_builds"), inventory.get("modules")]
    return "sha256:" + hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()
