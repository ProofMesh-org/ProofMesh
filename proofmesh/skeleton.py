"""Expand explicit Lean have-holes into closed child specs and strict glue."""

import re
import uuid

from .guard import MAX_PROOF_BYTES, visible_source
from .invites import string


_HEADER = re.compile(r"(?<![\w'!?.])have\s+([^\W\d][\w'!?]*)\s*:(?!=)")
_DELIMITER = re.compile(r":=|[()\[\]{}⟨⟩;\n]|(?<![\w'!?.])have(?![\w'!?.])")
_RHS = re.compile(r"\s*(?:(by)\s+)?(sorry)(?![\w'.])(?=[ \t\r]*(?:\n|$|[;)\]}⟩]))")
_INDENT = re.compile(r"[ \t]*")
_CHAR = re.compile(r"(?<![\w'])'(?:\\.|[^'\\\n])'")
_CLOSE = {"(": ")", "[": "]", "{": "}", "⟨": "⟩"}
_KEYWORDS = set("_ by have let in fun theorem def example match with if then else do for "
                "return where end namespace section variable forall sorry admit".split())


def _assignment(code, header):
    """Find the outer :=, stopping at the next tactic or enclosing delimiter."""
    closing = []
    line_indent = None
    for token in _DELIMITER.finditer(code, header.end()):
        value = token[0]
        if value in _CLOSE:
            closing.append(_CLOSE[value])
        elif value in _CLOSE.values():
            if not closing or closing.pop() != value:
                break
        elif value == "have" and not closing:
            break
        elif not closing:
            if value == ":=":
                return token
            if value == ";":
                break
            # A dedent ends an unparenthesized, multiline tactic argument.
            if line_indent is None:
                line_start = code.rfind("\n", 0, header.start()) + 1
                line_indent = len(code[line_start:header.start()].expandtabs())
            following = _INDENT.match(code, token.end())
            if (following.end() < len(code) and code[following.end()] not in "\r\n"
                    and len(following[0].expandtabs()) <= line_indent
                    and not code.startswith(":=", following.end())):
                break
    return None


def expand_skeleton(skeleton_proof, default_difficulty="chore", imports=None):
    """Return child specs and glue. Lean checks each extracted type outside the parent proof."""
    if default_difficulty not in ("chore", "normal"):
        raise ValueError("default_difficulty must be chore or normal")
    source = string(skeleton_proof, "skeleton_proof", MAX_PROOF_BYTES)
    # The strict file guard forbids strings and quoted identifiers, including raw strings.
    # Reject them before interpreting any comment marker or have inside them.
    if any(mark in source for mark in ('"', '«', '»')):
        raise ValueError("strings and quoted identifiers are forbidden in a skeleton")
    visible = visible_source(source)
    if visible is None:
        raise ValueError("unbalanced comment in skeleton")
    code = _CHAR.sub(lambda m: "x" * len(m[0]), visible)
    children, pieces, names = [], [], set()
    prefix = "micro_" + uuid.uuid4().hex
    previous = 0
    for header in _HEADER.finditer(code):
        assignment = _assignment(code, header)
        if assignment is None:
            continue
        rhs = _RHS.match(code, assignment.end())
        if rhs is None:
            continue
        name = header[1]
        if not (name[0].isalpha() or name.startswith("_")) or name in _KEYWORDS or name in names:
            raise ValueError("reserved or duplicate skeleton hole name: " + name)
        names.add(name)
        if len(names) > 8:
            raise ValueError("a skeleton requires 1 to 8 holes")
        node_id = f"{prefix}_{len(names)}"
        statement = visible[header.end():assignment.start()].strip()
        if not statement:
            raise ValueError("empty skeleton hole proposition")
        children.append(dict(node_id=node_id, hole_name=name, statement=statement, difficulty=default_difficulty,
                             imports=[] if imports is None else imports))
        # Change only the placeholder token, retaining comments, layout and the rest of the proof.
        pieces.extend((source[previous:rhs.start(2)], ("exact " if rhs[1] else "") + node_id))
        previous = rhs.end(2)
    if not children:
        raise ValueError("a skeleton requires 1 to 8 named have holes")
    glue = "".join(pieces) + source[previous:]
    if "sorry" in glue:
        raise ValueError("unexpected sorry outside a skeleton hole (including comments)")
    return children, glue


def forwards_only_hole(glue, child, hole_name):
    """Recognize the direct handoff idiom without guessing Lean equivalence."""
    name, node = re.escape(hole_name), re.escape(child["node_id"])
    direct = (rf"\s*by\s+have\s+{name}\s*:\s*{re.escape(child['statement'])}"
              rf"\s*:=\s*(?:by\s+exact\s+)?{node}\s*(?:;|\n)\s*exact\s+{name}\s*")
    return re.fullmatch(direct, visible_source(glue)) is not None
