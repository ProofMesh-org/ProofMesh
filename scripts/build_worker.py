"""Build a standalone worker.pyz and worker-bundle.json.

The Worker is assembled from a closed set of Engine modules. The closure gate
fails if a database, Host, service or pool module leaks in.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
from io import BytesIO
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "proofmesh"
FORBIDDEN = {
    "db", "service", "server", "rpc", "verifier_pool", "queue_backend",
    "submissions", "exploration", "merger", "certificates", "client_setup",
    "clients", "provider", "agent_config", "agent_discovery", "dashboard",
}
DEFAULT_ARGV = [
    "{python}", "-I", "{artifact}", "--url", "{host}", "--token-file", "{token_file}",
]
WORKER_VERSION_RE = re.compile(r'WORKER_VERSION\s*=\s*"([^"]+)"')
WORKER_PROTOCOL_RE = re.compile(r"WORKER_PROTOCOL\s*=\s*([0-9]+)")


def dependencies(name):
    tree = ast.parse((PACKAGE / f"{name}.py").read_text(encoding="utf-8"))
    deps = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.level == 1 and node.module:
            deps.add(node.module.split(".")[0])
        elif isinstance(node, ast.ImportFrom) and node.level == 1 and not node.module:
            for alias in node.names:
                if (PACKAGE / f"{alias.name}.py").is_file():
                    deps.add(alias.name)
        elif (isinstance(node, ast.ImportFrom) and node.level == 0
              and isinstance(node.module, str) and node.module.startswith("proofmesh.")):
            deps.add(node.module.split(".")[1])
        elif isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name.startswith("proofmesh."):
                    deps.add(alias.name.split(".")[1])
    return deps


def closure():
    seen = set()
    stack = ["worker"]
    while stack:
        name = stack.pop()
        if name in seen or not (PACKAGE / f"{name}.py").is_file():
            continue
        seen.add(name)
        stack.extend(dependencies(name))
    seen.add("__init__")
    return seen


def external_imports(modules):
    """Reject non-stdlib imports so the zipapp never needs pip at runtime."""
    found = set()
    for name in modules:
        tree = ast.parse((PACKAGE / f"{name}.py").read_text(encoding="utf-8"))
        for node in ast.walk(tree):
            roots = []
            if isinstance(node, ast.Import):
                roots = [alias.name.split(".")[0] for alias in node.names]
            elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
                roots = [node.module.split(".")[0]]
            for root in roots:
                if root != "proofmesh" and root != "__future__" and root not in sys.stdlib_module_names:
                    found.add(root)
    return found


def engine_version():
    match = re.search(r'__version__\s*=\s*"([^"]+)"',
                      (PACKAGE / "__init__.py").read_text(encoding="utf-8"))
    return match.group(1) if match else "unknown"


def git_commit():
    try:
        return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    except (OSError, subprocess.SubprocessError):
        return "unknown"


def write_zip(modules, version, protocol):
    output = BytesIO()
    with ZipFile(output, "w", compression=ZIP_DEFLATED) as bundle:
        def add(name, data):
            entry = ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            entry.compress_type = ZIP_DEFLATED
            entry.create_system = 3
            entry.external_attr = 0o644 << 16
            bundle.writestr(entry, data)

        add("__main__.py", b"from proofmesh.worker import main\nraise SystemExit(main())\n")
        for name in sorted(modules):
            if name == "worker_version":
                data = (f'"""Worker build identity."""\n\n'
                        f"WORKER_VERSION = {json.dumps(version)}\n"
                        f"WORKER_PROTOCOL = {int(protocol)}\n").encode()
            else:
                data = (PACKAGE / f"{name}.py").read_bytes()
            add(f"proofmesh/{name}.py", data)
    return output.getvalue()


def runtime_argv(runtime):
    """Turn runtime metadata into the Worker CLI args.

    The verifier image is now the execution environment: the bundle never puts
    image digests (or the old docker sandbox flags) into its argv.  A
    ``runtime.json`` may still describe the deployment; its ``backend`` and
    ``tier`` become Worker flags, while ``runtime.images`` stays metadata in
    worker-bundle.json for the Host to record and check the baseline against.
    """
    runtime = runtime if isinstance(runtime, dict) else {}
    argv = list(DEFAULT_ARGV)
    backend = runtime.get("backend")
    if backend in ("lean", "mock"):
        argv += ["--backend", backend]
    elif backend == "docker" or runtime.get("images"):
        # Docker was the sibling-container execution mode; the Worker inside the
        # image still speaks the Lean backend.
        argv += ["--backend", "lean"]
    tier = runtime.get("tier")
    if tier is not None:
        if tier not in ("basic", "heavy"):
            raise ValueError("runtime tier must be basic or heavy")
        argv += ["--tier", str(tier)]
    return argv


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "dist/worker")
    parser.add_argument("--worker-version")
    parser.add_argument("--runtime-json", type=Path,
                        help="optional JSON with backend/tier; runtime.images stays bundle metadata and is never argv")
    parser.add_argument("--argv-json", type=Path,
                        help="optional JSON array overriding the Worker argv template")
    args = parser.parse_args(argv)

    modules = closure()
    leaked = sorted(modules & FORBIDDEN)
    if leaked:
        parser.error("Worker closure includes Host-only modules: " + ", ".join(leaked))
    third_party = sorted(external_imports(modules))
    if third_party:
        parser.error("Worker closure imports non-stdlib packages: " + ", ".join(third_party))
    if "worker" not in modules:
        parser.error("worker module missing from closure")

    worker_version_source = (PACKAGE / "worker_version.py").read_text(encoding="utf-8")
    version_match = WORKER_VERSION_RE.search(worker_version_source)
    protocol_match = WORKER_PROTOCOL_RE.search(worker_version_source)
    version = args.worker_version or (version_match.group(1) if version_match else "0.0.0")
    protocol = int(protocol_match.group(1)) if protocol_match else 1
    runtime = json.loads(args.runtime_json.read_text(encoding="utf-8")) if args.runtime_json else None
    if args.argv_json is not None:
        worker_argv = json.loads(args.argv_json.read_text(encoding="utf-8"))
        if (not isinstance(worker_argv, list) or not worker_argv
                or any(not isinstance(item, str) for item in worker_argv)):
            parser.error("--argv-json must be a non-empty JSON array of strings")
    elif runtime is not None:
        try:
            worker_argv = runtime_argv(runtime)
        except ValueError as exc:
            parser.error(str(exc))
    else:
        worker_argv = list(DEFAULT_ARGV)
    data = write_zip(modules, version, protocol)

    args.out.mkdir(parents=True, exist_ok=True)
    archive = args.out / "worker.pyz"
    archive.write_bytes(data)
    digest = hashlib.sha256(data).hexdigest()
    (args.out / "worker.pyz.sha256").write_text(digest + "\n", encoding="ascii")
    manifest = {
        "schema": 1,
        "worker_version": version,
        "engine_version": engine_version(),
        "engine_commit": git_commit(),
        "protocol": {"min": protocol, "max": protocol},
        "artifact": "worker.pyz",
        "argv": worker_argv,
        "files": {"worker.pyz": {"sha256": digest, "size": len(data)}},
        "modules": sorted(modules),
    }
    if runtime is not None:
        manifest["runtime"] = runtime
    (args.out / "worker-bundle.json").write_text(
        json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps(manifest, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
