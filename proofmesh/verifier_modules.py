"""Pure module names and metadata shared by the verifier queue and worker inventories.

This module must stay free of Lean/Docker imports so Host admission and queue
code can load it without pulling in the compiler.  Inventory scanning lives in
:mod:`proofmesh.verifier_inventory`.
"""

import hashlib
import json
import re

from .guard import MAX_PROOF_BYTES


MODULE_IDENTIFIER = re.compile(r"[A-Za-z][A-Za-z0-9_]*")
MODULE_NAME = re.compile(rf"{MODULE_IDENTIFIER.pattern}(?:\.{MODULE_IDENTIFIER.pattern})*")
MODULE_FIELDS = ("modules", "l2_modules")
BUILD_FIELDS = {"modules": "module_builds", "l2_modules": "l2_module_builds",
                "certificate_modules": "certificate_module_builds"}
INVENTORY_FIELDS = (*BUILD_FIELDS, *BUILD_FIELDS.values())
BUILD_REF = re.compile(rf"({MODULE_NAME.pattern})@([0-9a-f]{{64}})")
IMAGE_ID_FIELDS = {"modules": "l1_image_id", "l2_modules": "l2_image_id"}
IMAGE_ID = re.compile(r"sha256:[0-9a-f]{64}")
# Identity of the local Lean workspace (toolchain, Mathlib revision, module builds).
# Same shape as the now-inert image digests so old validators keep working.
ENVIRONMENT_ID = IMAGE_ID
MAX_MODULE_COUNT = 16384
MAX_MODULE_NAME_LENGTH = MAX_PROOF_BYTES
MAX_INVENTORY_PARTS = 256
MAX_STAGED_BYTES = 64 * 1024 * 1024
MAX_MODULE_METADATA_LENGTH = 256


def mathlib_import(name):
    return name == "Mathlib" or name.startswith("Mathlib.")


def extension_imports(imports):
    return sorted({name for name in imports if not mathlib_import(name)})


def worker_supports_imports(kind_sql, required_sql, *, certificate=False):
    names = f"CASE WHEN {kind_sql}='L2' THEN '$.l2_modules' ELSE '$.modules' END"
    builds = f"CASE WHEN {kind_sql}='L2' THEN '$.l2_module_builds' ELSE '$.module_builds' END"
    if certificate:
        separate = "pm_json_type(worker.capabilities,'$.certificate_modules')='array'"
        names = f"CASE WHEN {separate} THEN '$.certificate_modules' ELSE {names} END"
        builds = f"CASE WHEN {separate} THEN '$.certificate_module_builds' ELSE {builds} END"
    path = f"CASE WHEN strpos(needed.value,'@')>0 THEN {builds} ELSE {names} END"
    subset = f"""NOT EXISTS (SELECT 1 FROM pm_json_each({required_sql}) AS needed WHERE NOT EXISTS (
        SELECT 1 FROM pm_json_each(worker.capabilities,{path}) AS available
        WHERE pm_json_type(worker.capabilities,{path})='array' AND available.value=needed.value))"""
    return f"""(({kind_sql}!='L2' AND worker.backend='mock'
                AND pm_json_type(worker.capabilities,'$.mock_static_imports')='true') OR {subset})"""


def worker_supports_profile(kind, profile):
    return f"({profile} IS NULL OR {profile}=pm_json_text(worker.capabilities, '$.overlay_profiles.' || {kind}))"


def module_inventory(paths):
    names = []
    for path in paths:
        if path.suffix != ".olean":
            continue
        parts = path.with_suffix("").parts
        if all(MODULE_IDENTIFIER.fullmatch(part) for part in parts):
            names.append(".".join(parts))
    return extension_imports(names)


def inventory_pages(inventories, budget):
    page = {field: [] for field in inventories}
    used = 0
    for field, names in inventories.items():
        for name in names:
            size = len(json.dumps(name))
            if size > budget:
                raise ValueError("module name exceeds heartbeat size")
            cost = size + (2 if page[field] else 0)
            if used + cost > budget or len(page[field]) == MAX_MODULE_COUNT:
                yield page
                page = {key: [] for key in inventories}
                used, cost = 0, size
            page[field].append(name)
            used += cost
    yield page


def valid_module_metadata(value):
    return value is None or (isinstance(value, str) and len(value) <= MAX_MODULE_METADATA_LENGTH
                             and value.isprintable())


def lake_metadata(read):
    toolchain = read("lean-toolchain").strip()
    try:
        packages = json.loads(read("lake-manifest.json")).get("packages", [])
        mathlib_rev = next((package.get("rev") for package in packages if package.get("name") == "mathlib"), None)
    except (ValueError, AttributeError, TypeError):
        mathlib_rev = None
    metadata = {"toolchain": toolchain or None, "mathlib_rev": mathlib_rev}
    return {field: value if valid_module_metadata(value) else None for field, value in metadata.items()}


def module_build_digest(hashes):
    return hashlib.sha256(json.dumps(hashes).encode()).hexdigest()
