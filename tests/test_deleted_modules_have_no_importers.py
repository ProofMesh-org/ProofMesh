"""Deleted helpers must not be imported from anywhere in this repository.

DEL-8 / DEL-10 / DEL-11 removed the demo scripts, the dispatch pilot/replay/trial
helpers and ``proofmesh/demo_task.py``.  A branch written before those deletions
can still add a new file that imports one of them — that is exactly what happened
to ``scripts/run_engine_probe.py`` — and the breakage only shows up at runtime,
long after review.

Parsing import statements is cheap, has no import side effects, and catches the
whole class instead of one file.
"""

import ast
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

REMOVED_MODULES = ("proofmesh.demo_task", "proofmesh.dispatch_pilot",
                   "proofmesh.dispatch_replay", "proofmesh.dispatch_trial")
REMOVED_ROOTS = ("examples",)


def imported_names():
    for directory in ("proofmesh", "scripts", "tests"):
        for path in sorted((ROOT / directory).rglob("*.py")):
            tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
            for node in ast.walk(tree):
                if isinstance(node, ast.ImportFrom):
                    if node.module:
                        yield path, node.module
                elif isinstance(node, ast.Import):
                    for alias in node.names:
                        yield path, alias.name


def test_nothing_imports_a_deleted_helper():
    offenders = []
    for path, module in imported_names():
        removed = module in REMOVED_MODULES or any(
            module == root or module.startswith(root + ".") for root in REMOVED_ROOTS)
        if removed:
            offenders.append(f"{path.relative_to(ROOT)}: {module}")
    assert not offenders, "imports of deleted modules: " + "; ".join(offenders)
