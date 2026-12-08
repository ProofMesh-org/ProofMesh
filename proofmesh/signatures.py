"""Read the operator's offline signature index without opening files on member requests."""

import json
import re
from itertools import chain, islice
from pathlib import Path

from .guard import is_base_import, is_grh_base_import


PAGE_BYTES = 8192
MAX_OFFSET = 2**63 - 1
MAX_QUERY_BYTES = 256
DEFAULT_RESULTS = 5
MAX_RESULTS = 20
MODULE_NAME = re.compile(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*")


def extension_module(name):
    return (isinstance(name, str) and len(name) <= 256 and MODULE_NAME.fullmatch(name)
            and not is_base_import(name) and name.split(".")[0] not in {"Init", "Lean", "Std", "Lake"})


def index_module(name):
    return bool(extension_module(name) or (isinstance(name, str) and len(name) <= 256
                and MODULE_NAME.fullmatch(name) and is_base_import(name)))


def in_scope(module, allowed, target):
    return module != target and (
        module in allowed
        or ("Mathlib" in allowed and (module.startswith("Mathlib.") or is_grh_base_import(module)))
        or ("ResearchSupport.GRH" in allowed and module.startswith("ResearchSupport.GRHSource."))
    )


def signature_index_ready(index, module):
    """Return whether an import has a registered signature index entry."""
    modules = index.modules
    if module == "Mathlib":
        return any(name == "Mathlib" or name.startswith("Mathlib.") for name in modules)
    if module == "ResearchSupport.GRH":
        return module in modules or any(name.startswith("ResearchSupport.GRHSource.") for name in modules)
    return module in modules


def json_bytes(value):
    return len(json.dumps(value, ensure_ascii=False).encode("utf-8"))


# Omit optional metadata containing an embedded local path. Math fractions such
# as "/2" do not count, while arbitrary absolute paths need an internal separator.
_LOCAL_PATH = re.compile(
    r"file://[^\s]+|(?:^|[\s(\"'=])(?:/(?:[^/\s]+/)+[^/\s]*|"
    r"/[^/\s]+\.(?:lean|json|md|toml|txt|ya?ml)|[A-Za-z]:[\\/][^\s]+|\\\\[^\\\s]+\\[^\s]+)"
)


def contains_local_path(value):
    """Return whether public metadata embeds a local filesystem path."""
    return bool(isinstance(value, str) and _LOCAL_PATH.search(value))


def minimal_signature(row):
    return dict(module=row["module"], name=row["name"], type=None, type_omitted="byte_limit")


def _match_rank(row, needle, tokens):
    """Rank one declaration against a lowercase query; None means no match."""
    name = row["name"].lower()
    if name == needle or name.endswith("." + needle):
        return 0
    if needle in name:
        return 1
    typ = " ".join(row["type"].lower().split())
    if needle in typ:
        return 2
    haystack = name + " " + typ
    if tokens and all(token in haystack for token in tokens):
        return 3
    doc = " ".join(row.get("docstring", "").lower().split())
    if doc:
        if needle in doc:
            return 4
        haystack += " " + doc
        if tokens and all(token in haystack for token in tokens):
            return 5
    return None


class SignatureIndex:
    def __init__(self, path=None):
        self.revision = None
        self.modules = {}
        if path is None:
            return
        catalog = json.loads(Path(path).read_text(encoding="utf-8"))
        if not isinstance(catalog, dict) or catalog.keys() != {"revision", "modules"}:
            raise ValueError("expected revision and modules in signature index")
        revision = catalog["revision"]
        if not isinstance(revision, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", revision):
            raise ValueError("invalid signature index revision")
        self.revision = revision
        if not isinstance(catalog["modules"], dict):
            raise ValueError("expected signature index modules")
        for module, declarations in catalog["modules"].items():
            if not index_module(module) or not isinstance(declarations, list):
                raise ValueError("invalid signature index module")
            rows = []
            for decl in declarations:
                if not isinstance(decl, dict) or not {"name", "type"} <= decl.keys() or decl.keys() - {"name", "type", "axioms", "channel", "kind", "docstring"}:
                    raise ValueError("expected a declaration name and type")
                name, typ = decl["name"], decl["type"]
                if (not isinstance(name, str) or not 0 < len(name.encode()) <= 1024
                        or not isinstance(typ, str) or not typ.strip()):
                    raise ValueError("invalid declaration in signature index")
                row = dict(module=module, name=name, type=typ)
                for key in ("channel", "kind", "docstring"):
                    if key in decl:
                        if not isinstance(decl[key], str) or len(decl[key].encode()) > 2048:
                            raise ValueError("invalid declaration metadata")
                        if not contains_local_path(decl[key]):
                            row[key] = decl[key]
                if "axioms" in decl:
                    axioms = decl["axioms"]
                    if not isinstance(axioms, list) or len(axioms) > 64 or any(
                            not isinstance(a, str) or len(a.encode()) > 1024 for a in axioms):
                        raise ValueError("invalid declaration axioms")
                    if not any(contains_local_path(a) for a in axioms):
                        row["axioms"] = axioms
                rows.append((row, json_bytes(row)))
            self.modules[module] = sorted(rows, key=lambda item: item[0]["name"])

    def page(self, allowed, target, module_name, offset):
        if type(offset) is not int or not 0 <= offset <= MAX_OFFSET:
            raise ValueError("offset must be a nonnegative 63-bit integer")
        if module_name is not None:
            if not index_module(module_name) or not in_scope(module_name, allowed, target):
                raise PermissionError("module is outside the task signature scope")
            if module_name not in self.modules:
                # An allowed dependency without a registered index is a Host catalogue gap,
                # not a member error: keep the retrieval path usable and explain the remedy.
                return dict(revision=self.revision, signatures=[], next_offset=None,
                            hint=("No signature index is registered for this module yet. Ask the Host operator "
                                  "to export it with proofmesh/export_signatures.lean and restart the Host with "
                                  "--import-signature-index (see docs/ARCHITECTURE.md). Until then use "
                                  "search_task_imports or the module's public Lean sources for names."))
            modules = [module_name]
        else:
            modules = sorted(m for m in self.modules if in_scope(m, allowed, target))
        page = dict(revision=self.revision, signatures=[], next_offset=None)
        total = sum(len(self.modules[module]) for module in modules)
        if offset >= total:
            return page
        rows = chain.from_iterable(self.modules[module] for module in modules)
        empty_bytes = json_bytes(page)  # Includes [] and the four bytes for null.
        rows_bytes = 0
        for index, (row, size) in enumerate(islice(rows, offset, None), start=offset):
            cursor = index + 1 if index + 1 < total else None
            header_bytes = empty_bytes - len("null") + json_bytes(cursor)
            if header_bytes + size > PAGE_BYTES:
                row = minimal_signature(row)
                size = json_bytes(row)
            added = size + (2 if page["signatures"] else 0)
            if header_bytes + rows_bytes + added > PAGE_BYTES:
                break  # The previous row already set the cursor for this page.
            page["signatures"].append(row.copy())
            page["next_offset"] = cursor
            rows_bytes += added
        return page

    def search(self, allowed, target, query, limit=DEFAULT_RESULTS, module_prefix=None, offset=0):
        """Match declaration names, types or docstrings across every allowed module, not just one page."""
        if not isinstance(query, str) or not query.strip() or len(query.encode("utf-8")) > MAX_QUERY_BYTES:
            raise ValueError(f"query must be 1 to {MAX_QUERY_BYTES} UTF-8 bytes")
        if type(limit) is not int or not 1 <= limit <= MAX_RESULTS:
            raise ValueError(f"limit must be an integer from 1 to {MAX_RESULTS}")
        if type(offset) is not int or not 0 <= offset <= MAX_OFFSET:
            raise ValueError("offset must be a nonnegative 63-bit integer")
        if module_prefix is not None and (not index_module(module_prefix) or
                not in_scope(module_prefix, allowed, target)):
            raise PermissionError("module is outside the task signature scope")
        needle = " ".join(query.lower().split())
        tokens = re.findall(r"\w+|[^\w\s]+", needle)
        matches = []
        for module in sorted(m for m in self.modules if in_scope(m, allowed, target)):
            if module_prefix and module != module_prefix and not module.startswith(module_prefix + "."):
                continue
            for row, _ in self.modules[module]:
                rank = _match_rank(row, needle, tokens)
                if rank is not None:
                    matches.append((rank, module, row))
        matches.sort(key=lambda item: (item[0], item[1], item[2]["name"]))
        result = dict(revision=self.revision, signatures=[], next_offset=None)
        for index, item in enumerate(matches[offset:offset + limit], offset):
            row = item[2].copy()
            candidate = dict(result, signatures=[*result["signatures"], row],
                             next_offset=index + 1 if index + 1 < len(matches) else None)
            if json_bytes(candidate) > PAGE_BYTES:
                if result["signatures"]:
                    break
                row = minimal_signature(row)
                candidate["signatures"][-1] = row
            if json_bytes(candidate) > PAGE_BYTES:
                break
            result = candidate
        return result
