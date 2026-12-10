"""Deleted helpers must not be imported from anywhere in this repository.

DEL-8 / DEL-10 / DEL-11 removed the demo scripts, the dispatch pilot/replay/trial
helpers and ``proofmesh/demo_task.py``.  A branch written before those deletions
can still add a new file that imports one of them — that is exactly what happened
to ``scripts/run_engine_probe.py`` — and the breakage only shows up at runtime,
long after review.

Parsing import statements is cheap, has no import side effects, and catches the
whole class instead of one file.

The first version of this guard only looked at ``ast.ImportFrom`` nodes with a
non-empty ``node.module`` and compared the result exactly, so it missed four
spellings that resolve to the same dead module:

* ``from . import demo_task`` (``module is None``, ``level == 1``);
* ``from .demo_task import x`` (``module`` is relative, not absolute);
* ``from proofmesh import demo_task`` (the module is the alias, not ``node.module``);
* ``import proofmesh.demo_task.sub`` / ``import examples.run_demo`` (prefixes).

Every spelling now resolves to a fully-qualified module name first, and the
comparison accepts the module itself or anything below it.
"""

import ast
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SCAN_DIRS = ("proofmesh", "scripts", "tests")

REMOVED_MODULES = ("proofmesh.demo_task", "proofmesh.dispatch_pilot",
                   "proofmesh.dispatch_replay", "proofmesh.dispatch_trial")
REMOVED_ROOTS = ("examples",)


def resolve_module(package_parts, level, module):
    """Resolve an ``ImportFrom`` target to its absolute dotted module name.

    ``package_parts`` are the components of the directory holding the scanned
    file (relative to the repository root), so ``scripts/x.py`` has
    ``("scripts",)``: ``from . import y`` is ``scripts.y`` and
    ``from ..proofmesh import y`` is ``proofmesh.y``.  A relative import that
    walks above the repository root has no absolute name and is skipped.
    """
    if level == 0:
        return module or None
    drop = level - 1
    if drop > len(package_parts):
        return None
    base = list(package_parts[:len(package_parts) - drop])
    if module:
        base.append(module)
    return ".".join(base) if base else None


def imported_modules(path, root):
    """Yield every module name an ``import`` statement in ``path`` refers to."""
    package_parts = path.relative_to(root).parent.parts
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom):
            resolved = resolve_module(package_parts, node.level, node.module)
            if resolved is None:
                continue
            yield resolved
            for alias in node.names:
                if alias.name != "*":
                    yield f"{resolved}.{alias.name}"
        elif isinstance(node, ast.Import):
            for alias in node.names:
                yield alias.name


def is_removed_module(module):
    """True when ``module`` is a removed helper or a module below one."""
    if not module:
        return False
    for removed in (*REMOVED_MODULES, *REMOVED_ROOTS):
        if module == removed or module.startswith(removed + "."):
            return True
    return False


def offenders(root=ROOT, directories=SCAN_DIRS):
    """List ``<relative path>: <module>`` for every import of a removed helper."""
    found = []
    for directory in directories:
        base = root / directory
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            for module in imported_modules(path, root):
                if is_removed_module(module):
                    found.append(f"{path.relative_to(root)}: {module}")
    return found


def test_nothing_imports_a_deleted_helper():
    found = offenders()
    assert not found, "imports of deleted modules: " + "; ".join(found)


BYPASS_CASES = (
    # Package-relative bare import: ``node.module`` is None and ``level`` is 1.
    ("proofmesh/relative_bare.py", "from . import demo_task\n"),
    # Package-relative module import: ``node.module`` carries no root package.
    ("proofmesh/relative_module.py", "from .demo_task import x\n"),
    # Package import: the deleted helper is only the alias name.
    ("scripts/package_import.py", "from proofmesh import demo_task\n"),
    # Submodule import: the dead module is a strict prefix of the imported name.
    ("scripts/submodule_import.py", "import proofmesh.demo_task.sub\n"),
    # Parent-relative import that walks out of the scanned directory.
    ("scripts/grandparent_relative.py", "from ..proofmesh import demo_task\n"),
    # Removed top-level package, reached through a child module.
    ("tests/examples_import.py", "import examples.run_demo\n"),
    # Removed top-level package imported on its own.
    ("tests/examples_root.py", "import examples\n"),
)


@pytest.mark.parametrize(("relative", "source"), BYPASS_CASES)
def test_guard_reports_removed_module_bypasses(tmp_path, relative, source):
    target = tmp_path / relative
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(source, encoding="utf-8")
    prefix = f"{target.relative_to(tmp_path)}: "
    found = offenders(tmp_path, SCAN_DIRS)
    assert any(item.startswith(prefix) for item in found), f"guard missed {source!r}: {found}"


POSITIVE_CASES = (
    # A live module in the same package.
    "from proofmesh import worker\n",
    "from proofmesh.worker import main\n",
    # Same prefix, different module: exact matching must not flag it.
    "from proofmesh import demo_task_v2\n",
    "from proofmesh.demo_task_v2 import x\n",
    "import proofmesh.demo_task_v2.sub\n",
    # Same prefix, different top-level package.
    "import examples_extra.run_demo\n",
    # Standard library and third-party imports stay untouched.
    "import ast\n",
    "from pathlib import Path\n",
)


@pytest.mark.parametrize("source", POSITIVE_CASES)
def test_guard_does_not_flag_live_or_similar_imports(tmp_path, source):
    target = tmp_path / "scripts" / "live.py"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(source, encoding="utf-8")
    assert offenders(tmp_path, ("scripts",)) == []
