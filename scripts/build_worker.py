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
WORKER_VERSION = re.compile(r'WORKER_VERSION\s*=\s*"([^"]+)"')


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
    """Turn runtime.images into the Worker CLI args without hard-coding digests."""
    images = runtime.get("images") if isinstance(runtime, dict) else None
    l1 = images.get("l1") if isinstance(images, dict) else None
    if not l1:
        return list(DEFAULT_ARGV)
    argv = [*DEFAULT_ARGV, "--backend", "lean", "--l1-sandbox", "docker",
            "--l1-image", str(l1), "--admission", "shared"]
    l2 = images.get("l2")
    if l2:
        argv += ["--l2-image", str(l2)]
    return argv


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "dist/worker")
    parser.add_argument("--worker-version")
    parser.add_argument("--runtime-json", type=Path,
                        help="optional JSON with backend/toolchain/images; injects --l1-image/--l2-image")
    parser.add_argument("--argv-json", type=Path,
                        help="optional JSON array overriding the Worker argv template")
    args = parser.parse_args(argv)

    modules = closure()
    leaked = sorted(modules & FORBIDDEN)
    if leaked:
        parser.error("Worker closure includes Host-only modules: " + ", ".join(leaked))
    if "worker" not in modules:
        parser.error("worker module missing from closure")

    version_match = WORKER_VERSION.search((PACKAGE / "worker_version.py").read_text(encoding="utf-8"))
    version = args.worker_version or (version_match.group(1) if version_match else "0.0.0")
    protocol = 1
    runtime = json.loads(args.runtime_json.read_text(encoding="utf-8")) if args.runtime_json else None
    if args.argv_json is not None:
        worker_argv = json.loads(args.argv_json.read_text(encoding="utf-8"))
        if (not isinstance(worker_argv, list) or not worker_argv
                or any(not isinstance(item, str) for item in worker_argv)):
            parser.error("--argv-json must be a non-empty JSON array of strings")
    elif runtime is not None:
        worker_argv = runtime_argv(runtime)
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
