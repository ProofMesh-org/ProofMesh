"""Lean and Docker module inventory scanning.

This module owns the subprocess/container half of the verifier module metadata.
It imports the local compiler helpers, so Host code that only needs module
metadata must import :mod:`proofmesh.verifier_modules` instead.
"""

import hashlib
import os
import re
import shlex
import subprocess
import tempfile
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from functools import lru_cache
from pathlib import Path, PurePosixPath

from .verifier import build_l1_bwrap_command, run_compiler
from .verifier_modules import IMAGE_ID, lake_metadata, module_build_digest, module_inventory


SCAN_TIMEOUT = 10
# Cold Docker images can spend several seconds starting before hashing Lean libraries.
IMAGE_SCAN_TIMEOUT = 60
CLEANUP_TIMEOUT = 15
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
                                 timeout=SCAN_TIMEOUT, local=True, lean_bin=lean_bin, temp_home=home)
        if status:
            raise ValueError("could not read the local Lake library search path")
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
    command = build_l1_bwrap_command(None, lean_bin=verifier.lean_bin, project_dir=project,
                                     memory=verifier.l1_memory_limit, pids_limit=verifier.l1_pids_limit,
                                     cpus=verifier.l1_cpus, use_systemd_scope=verifier.use_systemd_scope,
                                     timeout=SCAN_TIMEOUT, lake_args=("sh", "-c", LAKE_SCAN, "sh", *options))
    with tempfile.TemporaryFile() as output:
        status, _ = run_compiler(command, output=output, cwd=project, timeout=SCAN_TIMEOUT + 6, local=True,
                                 lean_bin=verifier.lean_bin)
        if status:
            raise ValueError("could not scan Lake libraries in the verifier sandbox")
        output.seek(0)
        return _read_scan_output(output)


@lru_cache(maxsize=4)
def _full_sandbox_inventory(project, verifier, stamp):
    # Heartbeats repeat frequently. Rehash the installed artifacts when any file changes.
    return _scanned_modules(_sandbox_scan(project, verifier).decode("utf-8", errors="replace"))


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
    project = Path(project_dir or ".").resolve()

    def read(name):
        try:
            return (project / name).read_text(encoding="utf-8")
        except (OSError, UnicodeError):
            return ""

    if required_modules is not None and not required_modules:
        return lake_metadata(read)
    if verifier is not None and verifier.active_sandbox == "bwrap":
        sandbox_project = project if project_dir else None
        if required_modules is None:
            stamp = _sandbox_scan(sandbox_project, verifier, "--stamp").partition(b"\0")[2]
            if stamp.strip(b"\0"):
                inventory = _full_sandbox_inventory(sandbox_project, verifier, hashlib.sha256(stamp).digest())
            else:
                inventory = _scanned_modules(_sandbox_scan(sandbox_project, verifier).decode("utf-8", errors="replace"))
        else:
            # Always rehash the selected artifacts inside the compiler sandbox before use.
            stems = [name.replace(".", "/") for name in required_modules]
            output = _sandbox_scan(sandbox_project, verifier, *stems)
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


def _scan_image(command):
    deadline = time.monotonic() + IMAGE_SCAN_TIMEOUT
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as process:
        # A thread can drain a subprocess pipe with the same deadline on Windows and POSIX.
        with ThreadPoolExecutor(1) as readers:
            pending = readers.submit(_read_scan_output, process.stdout)
            try:
                output = pending.result(timeout=max(0, deadline - time.monotonic()))
                status = process.wait(timeout=max(0, deadline - time.monotonic()))
            except TimeoutError as exc:
                raise subprocess.TimeoutExpired(command, IMAGE_SCAN_TIMEOUT) from exc
            finally:
                if process.poll() is None:
                    process.kill()
            if status:
                raise subprocess.CalledProcessError(status, command)
    return output.decode("utf-8", errors="replace")


def local_image_id(image):
    result = subprocess.run(["docker", "image", "inspect", "--format", "{{.Id}}", "--", image], timeout=SCAN_TIMEOUT,
                            check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    image_id = result.stdout.strip()
    if not IMAGE_ID.fullmatch(image_id):
        raise ValueError("invalid local Docker image ID")
    return image_id


def _image_inventory(image):
    container = f"proofmesh-inventory-{uuid.uuid4().hex}"
    try:
        output = _scan_image(
            ["docker", "run", "--rm", "--name", container, "--pull=never", "--network", "none", "--read-only",
             "--pids-limit", "64", "--memory", "256m", "--cap-drop", "ALL",
             "--security-opt", "no-new-privileges", "--user", "1000:1000",
             "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=256m", "--entrypoint", "sh", "--", image, "-c", IMAGE_SCAN],
        )
    except (subprocess.TimeoutExpired, ScanOutputTooLarge):
        with suppress(OSError, subprocess.TimeoutExpired):
            subprocess.run(["docker", "rm", "--force", container], timeout=CLEANUP_TIMEOUT, check=False,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        raise
    toolchain, manifest, paths = output.split("\0", 2)
    files = {"lean-toolchain": toolchain, "lake-manifest.json": manifest}
    return dict(**_scanned_modules(paths), **lake_metadata(files.get))


# A Docker content ID denotes immutable bytes. Tagged images are deliberately rescanned.
_inventory_by_image_id = lru_cache(maxsize=4)(_image_inventory)


def image_inventory(image):
    return _inventory_by_image_id(image) if IMAGE_ID.fullmatch(image) else _image_inventory(image)
