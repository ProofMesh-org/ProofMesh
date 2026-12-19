"""Goldbach-compatible static file-guard and sub-lemma hygiene utilities.

Mirrors the static guard rules from CGandGameEngineLearner/goldbach-proofs
(tools/goldbach.py and .github/scripts/outside-guard.mjs) so violations are
caught at L1 sub-lemma verification rather than at final submission.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

from .goldbach_contract import MAX_SOURCE_FILE_BYTES, MODULE

MAX_PROOF_BYTES = 2 * 1024 * 1024  # Internal Lean fragments and legacy certificate sources
MAX_COMMUNITY_IMPORTS = 32

_BOUND_L = r"(?<![A-Za-z0-9_])"
_BOUND_R = r"(?![A-Za-z0-9_])"

_FORBIDDEN_RE = re.compile(
    "".join(
        [
            r'"|[«»]|simproc|builtin_|native|bv_decide|ofReduce|reduceNat|reduceBool',
            r"|"
            + _BOUND_L
            + r"(?:Lean|System|IO|Elab|Meta|Lake|FS|Process|EIO)"
            + _BOUND_R,
            r"|_root_"
            + _BOUND_R
            + r"|RealWorld|BaseIO|include_str|notation|[A-Za-z0-9_]%|polyrith|initialize|run_cmd|run_tac|run_elab|run_meta|by_elab",
            r"|"
            + _BOUND_L
            + r"elab|"
            + _BOUND_L
            + r"macro|"
            + _BOUND_L
            + r"syntax"
            + _BOUND_R
            + r"|"
            + _BOUND_L
            + r"attribute"
            + _BOUND_R,
            r"|"
            + _BOUND_L
            + r"axiom"
            + _BOUND_R
            + r"|"
            + _BOUND_L
            + r"opaque"
            + _BOUND_R
            + r"|unsafe|"
            + _BOUND_L
            + r"partial"
            + _BOUND_R
            + r"|sorry|"
            + _BOUND_L
            + r"admit"
            + _BOUND_R,
            r"|#[a-z_][a-z_]{2,}|"
            + _BOUND_L
            + r"(?:implemented_by|extern)"
            + _BOUND_R,
            r"|`\([a-z]+\||\$\(|%\[|@\[|register_|declare_|lcProof|lcUnreachable|"
            + _BOUND_L
            + r"infix|"
            + _BOUND_L
            + r"prefix"
            + _BOUND_R
            + r"|"
            + _BOUND_L
            + r"postfix"
            + _BOUND_R,
            r"|set_option|binder_predicate|unif_hint|^\s*add_\w+|unseal|compile_inductive|irreducible_def",
            r"|" + _BOUND_L + r"variable" + _BOUND_R,
        ]
    ),
    re.MULTILINE,
)

_LIMIT_OPTION_BOUNDS = {
    "maxHeartbeats": (1, 400_000),
    "maxRecDepth": (1, 4_096),
    "synthInstance.maxSize": (1, 256),
    "synthInstance.maxHeartbeats": (1, 80_000),
}
_LIMIT_OPTION_RE = re.compile(
    r"set_option\s+(maxRecDepth|maxHeartbeats|synthInstance\.maxSize|synthInstance\.maxHeartbeats)\s+([0-9]+)\s+in(?![A-Za-z0-9_])"
)
_SIMP_ATTR_RE = re.compile(r"@\[(?:local )?simp\]")
_GLOBAL_SIMP_RE = re.compile(r"@\[simp\]")
_CONTROL_RE = re.compile(r"[\x00-\x08\x0b-\x1f\x7f]")
_INVISIBLE_RE = re.compile(r"[\u200b-\u200f\u202a-\u202e\u2060-\u2069\ufeff]")
_IMPORT_LINE_RE = re.compile(
    r"^[ \t]*import[ \t]+([A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*)[ \t]*$"
)
_IMPORT_WORD_RE = re.compile(r"(?:^|[^A-Za-z0-9_])import(?:[^A-Za-z0-9_]|$)")
_THEOREM_LINE_RE = re.compile(
    r"^\s*(?:@\[(?:local )?simp\] )?(?:(?:private|protected) )?theorem "
)


@dataclass(slots=True)
class GuardResult:
    ok: bool
    errors: list[str] = field(default_factory=list)
    imports: list[str] = field(default_factory=list)
    theorem_count: int = 0
    findings: list[dict] = field(default_factory=list)


_COMMENT_START = re.compile(r"--[^\n]*|/-|-/")
_BLOCK_MARKER = re.compile(r"/-|-/")
_COMMENT_OR_LITERAL = re.compile(
    _COMMENT_START.pattern
    + r'''|(?<![\w'])r(?P<hashes>#*)"|"(?:\\[\s\S]|[^"\\])*"?|«[^»]*»?'''
      r"|(?<![\w'])'(?:\\.|[^'\\\n])'"
)


GRH_BASE_MODULES = ("Main", "Statements")
GRH_BASE_PREFIXES = ("Lib.", "New.")
GRH_PROVED_THEOREMS = (
    "riemannHypothesis",
    "riemannZeta_eq_zero_re",
    "LFunction_ne_zero_of_half_lt_re",
    "LFunction_eq_zero_re",
    "LFunction_eq_zero_re_of_isPrimitive",
)


def is_grh_base_import(module):
    """判断模块是否属于 Goldbach 基线预编译的 Lean 已证明 GRH 库（Main/Statements/Lib.*/New.*）。"""
    return module in GRH_BASE_MODULES or module.startswith(GRH_BASE_PREFIXES)


def is_base_import(module):
    return module == "Mathlib" or module.startswith("Mathlib.") or is_grh_base_import(module)


def visible_source(source, *, mask_literals=False):
    """Mask comments and optionally literals and quoted names, preserving offsets."""
    visible = []
    pos = 0
    markers = _COMMENT_OR_LITERAL if mask_literals else _COMMENT_START
    while marker := markers.search(source, pos):
        visible.append(source[pos:marker.start()])
        if marker[0] == "-/":
            return None
        end = marker.end()
        if marker.lastgroup == "hashes":
            delimiter = '"' + marker["hashes"]
            stop = source.find(delimiter, end)
            end = len(source) if stop == -1 else stop + len(delimiter)
        elif marker[0] == "/-":
            depth = 1
            while depth:
                nested = _BLOCK_MARKER.search(source, end)
                if nested is None:
                    return None
                depth += 1 if nested[0] == "/-" else -1
                end = nested.end()
        hidden = source[marker.start():end]
        visible.append(re.sub(r"[^\n]+", lambda m: " " * len(m[0]), hidden))
        pos = end
    visible.append(source[pos:])
    return "".join(visible)


def _instance_is_local_scoped(visible: str, token_start: int) -> bool:
    """`local` anywhere in the current command prefix scopes the instance."""
    cut = max(
        (visible.rfind(sep, 0, token_start) + 1 for sep in (";", "\n")),
        default=0,
    )
    return (
        re.search(r"(?<![A-Za-z0-9_'])local(?![A-Za-z0-9_'])", visible[cut:token_start])
        is not None
    )


def check_scoped_fragment(code: str, *, allow_global_open: bool = False) -> list[str]:
    visible = visible_source(code)
    if visible is None:
        return ["unbalanced comment in fragment"]
    if (any(name in visible for name in ("ProofMeshHelpers", "ProofMesh.Node_", "proofMeshRootFrozenContract"))
            or re.search(r"\b(?:namespace|end)\s+ProofMesh\b", visible)):
        return ["reserved ProofMesh identifier in fragment"]
    depth = 0
    previous = None
    previous_end = 0
    for token in re.finditer(r"[\w.']+|[^\s]", visible):
        word = token.group()
        if word in ("namespace", "section", "mutual"):
            if previous not in (None, ";", "noncomputable", "public") and "\n" not in visible[previous_end:token.start()]:
                return ["block opener must start a command in fragment"]
            depth += 1
        elif word == "end":
            depth -= 1
            if depth < 0:
                return ["unbalanced 'end' escapes enclosing scope"]
        elif not allow_global_open and (word == "export" or (word == "instance" and not _instance_is_local_scoped(visible, token.start()))):
            return ["global instance or export in fragment"]
        previous = word
        previous_end = token.end()
    return ["unclosed section/namespace/mutual block in fragment"] if depth else []


def signature_present(source, signature):
    """Require the generated declaration, including its exact multi-line type."""
    visible = visible_source(source)
    if visible is None:
        return False
    signature = signature.replace("\r\n", "\n")
    visible = visible.replace("\r\n", "\n")
    declaration = r"^[ \t]*" + re.escape(signature) + r"\s+:=(?=\s|$)"
    if len(re.findall(declaration, visible, re.M)) != 1:
        return False
    name = re.match(r"theorem ([\w.']+)", signature)
    if name:
        same_name = r"\b(?:theorem|lemma|def|abbrev)\s+" + re.escape(name[1]) + r"(?![\w.'])"
        return len(re.findall(same_name, visible)) == 1
    return True


def normalize_sublemma_hygiene(code: str) -> str:
    """Downgrade global `@[simp]` to `@[local simp]` inside isolated sub-lemma blocks."""
    return _GLOBAL_SIMP_RE.sub("@[local simp]", code)


def check_lean_source(
    source: str,
    *,
    allowed_imports: set[str] | None = None,
    require_theorem: bool = True,
    allow_sorry: bool = False,
    forbid_global_simp: bool = False,
    target_module: str | None = None,
    max_community_imports: int = MAX_COMMUNITY_IMPORTS,
    single_file: bool = False,
) -> GuardResult:
    """Validate Lean source text against Goldbach's static file-guard rules."""
    if type(max_community_imports) is not int or not 1 <= max_community_imports <= 1024:
        raise ValueError("max_community_imports must be an integer from 1 to 1024")
    errors: list[str] = []
    findings: list[dict] = []
    byte_count = len(source.encode("utf-8"))
    if not byte_count:
        return GuardResult(ok=False, errors=["proof file is empty"])
    final_merge = (not single_file and require_theorem and not allow_sorry and forbid_global_simp
                   and allowed_imports is not None and target_module and MODULE.fullmatch(target_module))
    if not final_merge and byte_count > MAX_PROOF_BYTES:
        return GuardResult(False, [f"proof file exceeds {MAX_PROOF_BYTES} bytes (2 MiB)"])
    if final_merge and byte_count > MAX_SOURCE_FILE_BYTES:
        # Compile one canonical source, but require that the gateway can actually package it.
        from .goldbach_sources import submission_sources

        try:
            submission_sources("lean/" + target_module.replace(".", "/") + ".lean", source, "source")
        except ValueError as exc:
            return GuardResult(False, [str(exc)])
    if "\0" in source:
        errors.append("proof file holds a NUL byte")
    if _CONTROL_RE.search(source.replace("\r\n", "\n").replace("\n", "")):
        errors.append("proof file holds control characters")
    if _INVISIBLE_RE.search(source):
        errors.append("proof file holds invisible or direction-changing characters")

    lines = [line[:-1] if line.endswith("\r") else line for line in source.split("\n")]
    # Lean permits comments before and between imports. Scan the same masked
    # header as the verifier wrapper, but retain raw lines for the existing
    # forbidden-token and post-header import rules (including comments).
    visible = visible_source(source)
    if visible is None:
        errors.append("unbalanced comment in proof file")
        header_lines = lines
    else:
        header_lines = visible.split("\n")
        header_lines = [line[:-1] if line.endswith("\r") else line for line in header_lines]
    imports: list[str] = []
    idx = 0
    while idx < len(lines):
        line = header_lines[idx]
        if line.strip() == "":
            idx += 1
            continue
        m = _IMPORT_LINE_RE.match(line)
        if not m:
            break
        mod = m.group(1)
        imports.append(mod)
        if allowed_imports is not None:
            base_ok = is_base_import(mod)
            listed_ok = mod in allowed_imports or (
                "ResearchSupport.GRH" in allowed_imports
                and mod.startswith("ResearchSupport.GRHSource.")
            )
            if mod == target_module or not (base_ok or listed_ok):
                errors.append(f"line {idx + 1}: import {mod} is not allowed")
        idx += 1

    community_imports = [m for m in imports if m.startswith("Conjectures.")]
    if len(set(community_imports)) > max_community_imports:
        errors.append(
            f"community imports ({len(set(community_imports))}) exceed limit of {max_community_imports}"
        )

    for rest_idx in range(idx, len(lines)):
        if _IMPORT_WORD_RE.search(lines[rest_idx]):
            errors.append(
                f'line {rest_idx + 1}: the word "import" appears after the import header lines'
            )

    # Mask only accepted commands, preserving original line numbers even when
    # Lean whitespace separates the option, its value and "in" across lines.
    previous_start = 0
    option_line = 1

    def check_limit(match):
        nonlocal previous_start, option_line
        option_line += source.count("\n", previous_start, match.start())
        previous_start = match.start()
        opt, val = match.groups()
        lo, hi = _LIMIT_OPTION_BOUNDS[opt]
        digits = val.lstrip("0") or "0"
        if len(digits) > len(str(hi)) or not lo <= int(digits) <= hi:
            errors.append(f"line {option_line}: set_option {opt} {val} out of allowed range [{lo}, {hi}]")
            return match[0]
        return "\n" * match[0].count("\n")

    bounded_lines = _LIMIT_OPTION_RE.sub(check_limit, source).split("\n")
    theorem_count = 0
    for line_no, line in enumerate(lines, 1):
        if forbid_global_simp and _GLOBAL_SIMP_RE.search(line):
            errors.append(
                f"line {line_no}: use @[local simp] instead of global @[simp] inside sub-lemma blocks"
            )
        # Keep a separator so stripping an attribute cannot join adjacent tokens.
        cleaned = _SIMP_ATTR_RE.sub(" ", bounded_lines[line_no - 1])
        if allow_sorry:
            cleaned = re.sub(r"(?<![A-Za-z0-9_])sorry(?![A-Za-z0-9_])", "", cleaned)
        bad = _FORBIDDEN_RE.search(cleaned)
        if bad:
            tok = bad.group(0).strip()
            hint = " (use Nat.mod a b instead of a%b)" if re.match(r"^[A-Za-z0-9_]%$", tok) else ""
            errors.append(
                f'line {line_no}: "{tok}" is not allowed in a proof file (code or comment){hint}'
            )
            findings.append(dict(rule="forbidden-token", line=line_no, token=tok))
        if visible is not None and _THEOREM_LINE_RE.match(header_lines[line_no - 1]):
            theorem_count += 1

    if require_theorem and theorem_count == 0:
        errors.append("the file holds no theorem declaration")

    return GuardResult(
        ok=len(errors) == 0,
        errors=errors,
        imports=imports,
        theorem_count=theorem_count,
        findings=findings,
    )
