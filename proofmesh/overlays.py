"""Immutable registry records and the verifier's private, host-local artifact cache."""

import hashlib
import json
import os
import re
import tempfile
from pathlib import Path

from .guard import MAX_PROOF_BYTES, check_lean_source
from .verifier_modules import BUILD_REF, MODULE_NAME, extension_imports


MODULE_REF = re.compile(rf"({MODULE_NAME.pattern})@([a-f0-9]{{64}})")


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def overlay_profile(toolchain, mathlib_rev):
    if (not isinstance(toolchain, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/+-]{0,127}", toolchain)
            or mathlib_rev is not None and (not isinstance(mathlib_rev, str) or not re.fullmatch(r"[a-f0-9]{40}", mathlib_rev))):
        return None
    return json.dumps([toolchain, mathlib_rev], separators=(",", ":"))


def version_hash(name, source_hash, toolchain, mathlib_rev, dependencies, static_imports):
    identity = [name, source_hash, toolchain, mathlib_rev, dependencies, static_imports]
    return sha256(json.dumps(identity, sort_keys=True, separators=(",", ":")).encode())


def module_manifest(conn, ref):
    match = MODULE_REF.fullmatch(ref)
    if match is None:
        raise KeyError(ref)
    row = conn.execute("SELECT * FROM verifier_modules WHERE module_name=? AND version_sha256=?", match.groups()).fetchone()
    if row is None:
        raise KeyError(ref)
    manifest = dict(row)
    manifest["dependencies"] = json.loads(manifest["dependencies"])
    manifest["static_imports"] = json.loads(manifest["static_imports"])
    manifest["content_sha256"] = sha256(manifest["source"].encode("utf-8"))
    return manifest


def latest_pins(conn, names):
    pins = {}
    for name in sorted(set(names)):
        row = conn.execute("""SELECT version_sha256 FROM verifier_modules WHERE module_name=?
                              ORDER BY seq DESC LIMIT 1""", (name,)).fetchone()
        if row:
            pins[name] = row["version_sha256"]
    return pins


def static_builds(recorded, ref):
    # Old registry rows recorded only names. The original audit cannot attest to a
    # particular compiled artifact, so choosing the current worker's build is unsafe.
    if recorded == []:
        return {}
    if not isinstance(recorded, dict):
        raise ValueError(f"static extension builds are unknown for {ref}; re-audit this module")
    for name, digest in recorded.items():
        if not isinstance(digest, str) or not BUILD_REF.fullmatch(f"{name}@{digest}"):
            raise ValueError(f"invalid static extension build for {name}")
    return recorded


def overlay_plan(conn, imports, pins, profile=None):
    refs = []
    chosen = {}
    static = set()
    pinned_static = {}
    for name in imports:
        digest = pins.get(name)
        if not digest:
            static.add(name)
            continue
        row = conn.execute("""SELECT toolchain,mathlib_rev,dependencies,static_imports FROM verifier_modules
                              WHERE module_name=? AND version_sha256=?""", (name, digest)).fetchone()
        if row is None:
            raise ValueError(f"pinned overlay is unavailable: {name}@{digest}")
        required_profile = overlay_profile(row["toolchain"], row["mathlib_rev"])
        if profile is not None and profile != required_profile:
            raise ValueError(f"incompatible overlay toolchain or Mathlib revision: {name}")
        profile = required_profile
        for module, build in static_builds(json.loads(row["static_imports"]), f"{name}@{digest}").items():
            if pinned_static.setdefault(module, build) != build:
                raise ValueError(f"conflicting audited static extension builds for {module}")
            static.add(module)
        for ref in [*json.loads(row["dependencies"]), f"{name}@{digest}"]:
            module, _, version = ref.partition("@")
            if module in chosen and chosen[module] != version:
                raise ValueError(f"conflicting overlay versions for {module}")
            if module not in chosen:
                chosen[module] = version
                refs.append(ref)
    conflicts = static & chosen.keys()
    if conflicts:
        raise ValueError("overlay and static imports overlap: " + ", ".join(sorted(conflicts)))
    required = [f"{name}@{pinned_static[name]}" if name in pinned_static else name for name in sorted(static)]
    return refs, required, profile


def merged_overlay_plan(conn, source, pins):
    imports = extension_imports(check_lean_source(source).imports)
    refs, required, profile = overlay_plan(conn, imports, json.loads(pins))
    return json.dumps(refs), json.dumps(required), profile


def cached_overlays(root):
    if root.is_symlink() or not root.is_dir():
        return []
    names = []
    for entry in root.iterdir():
        match = MODULE_REF.fullmatch(entry.name)
        if not match or entry.is_symlink() or not entry.is_dir():
            continue
        artifact = Path(*match[1].split(".")).with_suffix(".olean")
        if any((build / artifact).is_file() for build in entry.iterdir() if re.fullmatch(r"[a-f0-9]{64}", build.name)):
            names.append(entry.name)
    return sorted(names)[:256]


class OverlayCache:
    def __init__(self, root):
        self.root = Path(root)
        self.root.mkdir(mode=0o700, parents=True, exist_ok=True)
        if (self.root.is_symlink() or not self.root.is_dir()
                or os.name != "nt" and (self.root.stat().st_mode & 0o077 or self.root.stat().st_uid != os.getuid())):
            raise ValueError("overlay cache must be a private directory owned by the worker")

    def prepare(self, refs, profile, runtime, fetch, compile_module, *, required_builds=()):
        paths = {}
        for ref in refs:
            match = MODULE_REF.fullmatch(ref)
            if match is None:
                raise ValueError("invalid overlay module reference")
            name, digest = match.groups()
            relative = Path(*name.split("."))
            manifest = fetch(ref)
            if not isinstance(manifest, dict) or not isinstance(manifest.get("source"), str):
                raise ValueError(f"invalid overlay response: {ref}")
            source = manifest["source"].encode("utf-8")
            dependencies = manifest.get("dependencies")
            source_hash = sha256(source)
            version = version_hash(name, source_hash, manifest.get("toolchain"), manifest.get("mathlib_rev"),
                                   dependencies, manifest.get("static_imports", []))
            if (manifest.get("module_name") != name or manifest.get("content_sha256") != source_hash
                    or digest not in (source_hash, version) or manifest.get("version_sha256", digest) != digest
                    or len(source) > MAX_PROOF_BYTES
                    or overlay_profile(manifest.get("toolchain"), manifest.get("mathlib_rev")) != profile
                    or not isinstance(dependencies, list) or any(not isinstance(dep, str) or dep not in paths for dep in dependencies)):
                raise ValueError(f"invalid overlay source or dependencies: {ref}")
            static = static_builds(manifest.get("static_imports", []), ref)
            if any(f"{module}@{build}" not in required_builds for module, build in static.items()):
                raise ValueError(f"missing audited static extension build in job plan: {ref}")
            key = sha256(json.dumps([profile, runtime, dependencies]).encode())
            folder = self.root / ref
            folder.mkdir(mode=0o700, exist_ok=True)
            if folder.is_symlink():
                raise ValueError("overlay cache contains a symlink")
            destination = folder / key
            artifact = relative.with_suffix(".olean")
            if not self._ready(destination, artifact):
                with tempfile.TemporaryDirectory(prefix=".build-", dir=folder) as tmp:
                    source_dir, output = Path(tmp, "src"), Path(tmp, "out")
                    lean_file = source_dir / relative.with_suffix(".lean")
                    lean_file.parent.mkdir(parents=True)
                    lean_file.write_bytes(source)
                    (output / artifact).parent.mkdir(parents=True)
                    compile_module(source_dir, output, relative, [paths[dep] for dep in dependencies])
                    if not self._ready(output, artifact):
                        raise ValueError(f"overlay compiler did not produce {ref}")
                    try:
                        output.rename(destination)
                    except OSError:
                        if not self._ready(destination, artifact):
                            raise
            paths[ref] = destination
        return list(paths.values())

    @staticmethod
    def _ready(directory, artifact):
        path = directory / artifact
        if directory.is_symlink() or any(part.is_symlink() for part in (*path.parents, path) if part.is_relative_to(directory)):
            raise ValueError("overlay artifacts must use regular paths")
        return path.is_file()
