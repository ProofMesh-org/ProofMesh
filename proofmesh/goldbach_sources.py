"""Package a verified ProofMesh merge into the official Goldbach source layout."""

import re

from .goldbach_contract import MAX_BUNDLE_BYTES, MAX_BUNDLE_FILES, MAX_SOURCE_FILE_BYTES, MODULE
from .guard import MAX_PROOF_BYTES, visible_source

_IDENT = r"[A-Za-z][A-Za-z0-9_]*"
_TARGET = re.compile(rf"lean/(?P<module>{_IDENT}(?:/{_IDENT})*)\.lean")
_IMPORTS = re.compile(rf"(?:import {_IDENT}(?:\.{_IDENT})*\n)*")
_NODE = re.compile(rf"section\nnamespace ProofMesh\.Node_({_IDENT})\n")
_CONTRACT = re.compile(
    r"section\nprivate abbrev proofMeshRootFrozenContract"
    r"(?: : Prop :=\n| \(witness : \(\n(?:  [^\n]*\n|\n)+\) → True := fun _ => True.intro\) : Prop :=\n)"
    r"(?:  [^\n]*\n|\n)+end\n\n"
)
_SHAPE_ERROR = "oversized proof lacks complete, canonical ProofMesh merge sections"


def _merge_sections(source, module):
    # Mask comments, strings and quoted identifiers before locating compiler-generated
    # delimiters. Offsets deliberately refer to the original Unicode source.
    visible = visible_source(source, mask_literals=True)
    if visible is None:
        raise ValueError(_SHAPE_ERROR)
    imports_end = _IMPORTS.match(visible).end()
    contract_start = visible.find("section\nprivate abbrev proofMeshRootFrozenContract", imports_end)
    if contract_start < 0:
        raise ValueError(_SHAPE_ERROR)
    prelude = source[imports_end:contract_start]
    # Imported declarations and module-local/private prelude settings need different
    # visibility across files. Official catalogue preludes contain licensing comments.
    prelude_commands = visible_source(prelude)
    if prelude_commands is None or not re.fullmatch(
        r"\s*(?:section\nnamespace ProofMesh\.Shared\n\s*end ProofMesh\.Shared\nend\s*)?", prelude_commands
    ):
        raise ValueError("oversized proof has an unsupported shared prelude")
    contract = _CONTRACT.match(visible, contract_start)
    if not contract:
        raise ValueError(_SHAPE_ERROR)
    pos = contract.end()
    nodes = []
    names = set()
    while opening := _NODE.match(visible, pos):
        name = opening[1]
        if name in names:
            raise ValueError(_SHAPE_ERROR)
        names.add(name)
        marker = f"\nend ProofMesh.Node_{name}\nend\n\n"
        close = visible.find(marker, opening.end())
        if close < 0:
            raise ValueError(_SHAPE_ERROR)
        commands = visible[opening.end():close]
        if (not re.search(r"^theorem goal\s*:", commands, re.M)
                or re.search(r"^(?:end|namespace) ProofMesh\.Node_|\bproofMeshRootFrozenContract\b", commands, re.M)):
            raise ValueError(_SHAPE_ERROR)
        end = close + len(marker)
        nodes.append(source[pos:end].encode())
        pos = end
    root = visible[pos:]
    if (not nodes or not root.startswith("section\n")
            or not re.search(rf"^theorem {re.escape(module)}\s*:", root, re.M)
            or re.search(r"^(?:end|namespace) ProofMesh\.Node_", root, re.M)
            or not root.rstrip().endswith(f"\nend\n\nexample : proofMeshRootFrozenContract := @{module}")):
        raise ValueError(_SHAPE_ERROR)
    return source[:imports_end].encode(), (source[imports_end:contract.end()] + source[pos:]).encode(), nodes


def submission_sources(target: str, source: str, submit_format: str) -> dict[str, bytes]:
    """Return the exact repository paths and bytes to stage for one verified merge."""
    path = _TARGET.fullmatch(target)
    if not path:
        raise ValueError("invalid Goldbach proof destination")
    if submit_format not in {"lean", "source", "kproof"}:
        raise ValueError("unsupported Goldbach submission format")
    original = source.encode()
    # KProof is bound to the unmodified source and uses the legacy certificate adapter.
    limit = MAX_PROOF_BYTES if submit_format == "kproof" else MAX_SOURCE_FILE_BYTES
    if len(original) <= limit:
        return {target: original}
    if submit_format == "kproof":
        raise ValueError("oversized KProof source cannot be split without invalidating its certificate")
    if len(original) > MAX_BUNDLE_BYTES:
        raise ValueError("Goldbach source bundle exceeds the total byte limit")
    module = path["module"].replace("/", ".")
    if not MODULE.fullmatch(module):
        raise ValueError("invalid Goldbach multi-file proof destination")
    imports, root, nodes = _merge_sections(source, module)
    files = {}
    prefix = target.removesuffix(".lean")
    part = bytearray(imports)
    part_number = 1
    for node in nodes:
        if len(part) + len(node) > MAX_SOURCE_FILE_BYTES:
            if part_number == 1 and part == imports:
                raise ValueError("individual proof node exceeds the Goldbach file size limit (128 KiB including imports)")
            files[f"{prefix}/Part{part_number}.lean"] = bytes(part)
            part = bytearray(f"import {module}.Part{part_number}\n\n".encode())
            part_number += 1
        if len(part) + len(node) > MAX_SOURCE_FILE_BYTES:
            raise ValueError("individual proof node exceeds the Goldbach file size limit (128 KiB including imports)")
        part.extend(node)
    files[f"{prefix}/Part{part_number}.lean"] = bytes(part)
    files[target] = imports + f"import {module}.Part{part_number}\n".encode() + root
    if len(files[target]) > MAX_SOURCE_FILE_BYTES:
        raise ValueError("root proof exceeds the Goldbach file size limit (128 KiB including imports)")
    if len(files) > MAX_BUNDLE_FILES or sum(map(len, files.values())) > MAX_BUNDLE_BYTES:
        raise ValueError("Goldbach source bundle exceeds the file count or total byte limit")
    return files
