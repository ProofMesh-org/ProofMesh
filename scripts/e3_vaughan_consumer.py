#!/usr/bin/env python3
"""Reproduce the E3 independent Lean consumer of a pinned toolkit theorem.

This is a verification harness, not a second Lean build system.  It pins the
catalog entry and provider source by SHA-256, checks the small consumer with
ProofMesh's Goldbach file-guard mirror, compiles only that provider module and
the consumer against a caller-prepared Lean 4.36.0/Mathlib checkout, and reads
the consumer's transitive axioms from a temporary audit source.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable
import urllib.request

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_MANIFEST = REPO_ROOT / "contracts" / "e3" / "vaughan-consumer.json"
AXIOM_LINE = re.compile(
    r"^(?P<name>[^\n]+?)\s+depends on axioms:\s*\[(?P<axioms>[^\]]*)\]\s*$",
    re.MULTILINE,
)
NO_AXIOM_LINE = re.compile(
    r"^(?P<name>[^\n]+?)\s+does not depend on any axioms\s*$",
    re.MULTILINE,
)
LEAN_VERSION = re.compile(r"Lean \(version (?P<version>[^,]+),.*?\bcommit (?P<commit>[0-9a-f]{40})\b")
MODULE_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)*$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
MAX_SOURCE_BYTES = 10 * 1024 * 1024


class E3VerificationError(RuntimeError):
    """The pinned E3 evidence does not match what was actually checked."""


@dataclass(frozen=True)
class CommandResult:
    name: str
    argv: list[str]
    display_argv: list[str]
    exit_code: int
    elapsed_ms: int
    stdout: str
    stderr: str


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def _read_json(path: Path) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise E3VerificationError(f"cannot read JSON {path}: {exc}") from exc
    if not isinstance(value, dict):
        raise E3VerificationError(f"expected a JSON object in {path}")
    return value


def load_manifest(path: Path | None = None) -> dict[str, Any]:
    manifest_path = Path(path) if path is not None else DEFAULT_MANIFEST
    manifest = _read_json(manifest_path)
    if manifest.get("schema_version") != 1 or manifest.get("kind") != "proofmesh.e3.lean_consumer":
        raise E3VerificationError("unsupported E3 manifest")
    return manifest


def _safe_rel_path(root: Path, rel: Any, label: str) -> Path:
    if not isinstance(rel, str) or not rel.strip() or "\x00" in rel:
        raise E3VerificationError(f"invalid {label}: must be a non-empty relative path")
    normalized = rel.replace("\\", "/")
    if normalized.startswith("/") or (len(normalized) >= 2 and normalized[1] == ":"):
        raise E3VerificationError(f"invalid {label}: absolute paths are not allowed ({rel!r})")
    rel_path = Path(*[part for part in normalized.split("/") if part not in ("", ".")])
    if not rel_path.parts or ".." in rel_path.parts:
        raise E3VerificationError(f"invalid {label}: path traversal is not allowed ({rel!r})")
    root_resolved = root.resolve()
    candidate = (root_resolved / rel_path).resolve()
    if not candidate.is_relative_to(root_resolved):
        raise E3VerificationError(f"invalid {label}: path escapes root ({rel!r})")
    return candidate


def _validate_module_name(name: Any, label: str) -> str:
    if not isinstance(name, str) or not MODULE_RE.fullmatch(name):
        raise E3VerificationError(f"invalid {label}: {name!r}")
    return name


def _strip_lean_comments(source: str) -> str:
    out: list[str] = []
    i = 0
    n = len(source)
    block_depth = 0
    in_string = False
    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        if block_depth > 0:
            if ch == "/" and nxt == "-":
                block_depth += 1
                i += 2
            elif ch == "-" and nxt == "/":
                block_depth -= 1
                i += 2
            else:
                if ch == "\n":
                    out.append("\n")
                i += 1
        elif in_string:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(nxt)
                i += 2
            elif ch == '"':
                in_string = False
                i += 1
            else:
                i += 1
        else:
            if ch == "-" and nxt == "-":
                while i < n and source[i] != "\n":
                    i += 1
            elif ch == "/" and nxt == "-":
                block_depth = 1
                i += 2
            elif ch == '"':
                in_string = True
                out.append(ch)
                i += 1
            else:
                out.append(ch)
                i += 1
    return "".join(out)


def snapshot_entry(manifest: dict[str, Any], repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    """Check that the manifest repeats one exact, importable catalog entry."""
    _validate_module_name(manifest.get("module"), "manifest module")
    theorems = (manifest.get("consumer") or {}).get("theorems")
    if not isinstance(theorems, list) or not theorems:
        raise E3VerificationError("manifest consumer.theorems must be a non-empty list")
    for thm in theorems:
        _validate_module_name(thm, "consumer theorem")
    snapshot_path = _safe_rel_path(repo_root, manifest.get("snapshot_path"), "snapshot_path")
    snapshot = _read_json(snapshot_path)
    expected = {
        "snapshot_kind": "toolkit_catalog_v2",
        "schema_version": 2,
        "source_repo": manifest["source_repo"],
        "revision": manifest["source_revision"],
        "lean_toolchain": manifest["toolchain"],
        "mathlib_rev": manifest["mathlib_revision"],
    }
    for field, want in expected.items():
        got = snapshot.get(field)
        if got != want:
            raise E3VerificationError(
                f"snapshot {field} mismatch: got {got!r}, expected {want!r}"
            )
    entry = next(
        (item for item in snapshot.get("entries", []) if item.get("id") == manifest["entry_id"]),
        None,
    )
    if entry is None:
        raise E3VerificationError(f"catalog entry not found: {manifest['entry_id']}")
    checks = {
        "kind": manifest["entry_kind"],
        "import": manifest["module"],
        "path": manifest["source_path"],
        "unconditional": True,
        "assumes_grh": False,
    }
    for field, want in checks.items():
        got = entry.get(field)
        if got != want:
            raise E3VerificationError(f"catalog entry {field} mismatch: got {got!r}, expected {want!r}")
    for flag in ("assumes_rh", "assumes_eh"):
        if flag in entry and entry[flag] is not False:
            raise E3VerificationError(
                f"catalog entry {flag} must be false when present, got {entry[flag]!r}"
            )
    if entry.get("source_kind") != "lean":
        raise E3VerificationError("catalog entry is not a Lean source entry")
    if "all_finite" not in (entry.get("applicable_shift_regimes") or []):
        raise E3VerificationError("catalog entry does not cover the finite-sum scope used here")
    missing = sorted(set(manifest["declarations"]) - set(entry.get("symbols") or []))
    if missing:
        raise E3VerificationError("catalog entry omits declared symbols: " + ", ".join(missing))
    return entry


def consumer_source(manifest: dict[str, Any], repo_root: Path = REPO_ROOT) -> tuple[str, str]:
    rel = manifest["consumer"]["fixture"]
    fixture_path = _safe_rel_path(repo_root, rel, "consumer.fixture")
    raw = fixture_path.read_bytes()
    if b"\r" in raw:
        raise E3VerificationError("consumer fixture must use LF line endings")
    digest = sha256_bytes(raw)
    if digest != manifest["consumer"]["sha256"]:
        raise E3VerificationError(
            f"consumer SHA-256 mismatch: got {digest}, expected {manifest['consumer']['sha256']}"
        )
    return rel, raw.decode("utf-8")


def main_site_format_report(manifest: dict[str, Any], source: str, repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    """Run ProofMesh's static mirror of the Goldbach file-guard on the consumer."""
    if str(repo_root) not in sys.path:
        sys.path.insert(0, str(repo_root))
    from proofmesh.guard import check_lean_source

    consumer = manifest["consumer"]
    guard = check_lean_source(
        source,
        allowed_imports=set(consumer["allowed_imports"]),
        require_theorem=True,
        allow_sorry=False,
        forbid_global_simp=True,
        target_module=consumer["main_site_module"],
    )
    report: dict[str, Any] = {
        "accepted": guard.ok,
        "errors": list(guard.errors),
        "imports": list(guard.imports),
        "theorem_count": guard.theorem_count,
        "allowed_imports": list(consumer["allowed_imports"]),
        "target_module": consumer["main_site_module"],
    }
    if not guard.ok:
        return report
    if guard.imports != consumer["allowed_imports"]:
        report["accepted"] = False
        report["errors"].append("consumer imports differ from the manifest allowlist")
        return report
    stripped_source = _strip_lean_comments(source)
    for theorem in consumer["theorems"]:
        short_name = theorem.rsplit(".", 1)[-1]
        if not re.search(rf"(?m)^theorem\s+{re.escape(short_name)}\b", stripped_source):
            report["accepted"] = False
            report["errors"].append(f"declared consumer theorem not found: {theorem}")
    return report


def _git_head(repo: Path) -> str | None:
    try:
        out = subprocess.run(
            ["git", "-C", str(repo), "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=15,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if out.returncode != 0:
        return None
    value = out.stdout.strip()
    return value or None


def check_public_main_site_local_checker(
    repo: Path,
    manifest: dict[str, Any],
    source: str,
    *,
    expected_checker_sha256: str | None = None,
) -> dict[str, Any]:
    """Invoke the public Goldbach checkout's own local_check_proof if supplied."""
    checker = repo / "tools" / "goldbach.py"
    if not checker.is_file():
        raise E3VerificationError(f"main-site checker not found: {checker}")
    checker_digest = sha256_file(checker)
    if expected_checker_sha256 is not None:
        if not SHA256_RE.fullmatch(expected_checker_sha256):
            raise E3VerificationError("expected_checker_sha256 must be 64 lowercase hex characters")
        if checker_digest != expected_checker_sha256:
            raise E3VerificationError(
                f"main-site checker SHA-256 mismatch: got {checker_digest}, "
                f"expected {expected_checker_sha256}"
            )
    spec = importlib.util.spec_from_file_location("proofmesh_e3_public_main_site", checker)
    if spec is None or spec.loader is None:
        raise E3VerificationError("cannot load the public main-site checker")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    gap = {
        "module": manifest["consumer"]["main_site_module"],
        "imports": list(manifest["consumer"]["allowed_imports"]),
    }
    try:
        module.local_check_proof(source.encode("utf-8"), gap, repo)
    except SystemExit as exc:
        raise E3VerificationError(f"public main-site checker refused the fixture: {exc}") from exc
    return {
        "accepted": True,
        "repo_commit": _git_head(repo),
        "checker_sha256": checker_digest,
        "gap_imports": gap["imports"],
        "note": "static checker only; no lease, upload or acceptance was performed",
    }


def _normalize_axiom_subject(raw: str) -> str:
    name = raw.strip().strip("'").strip()
    if name.startswith("_root_."):
        name = name.removeprefix("_root_.")
    return name


def parse_axiom_output(output: str) -> dict[str, list[str]]:
    """Parse Lean #print axioms output, rejecting duplicate or unexpected lines."""
    result: dict[str, list[str]] = {}
    spans: list[tuple[int, int]] = []
    for match in AXIOM_LINE.finditer(output):
        spans.append(match.span())
        name = _normalize_axiom_subject(match.group("name"))
        if not name or name in result:
            raise E3VerificationError(f"duplicate or empty axiom report for {name!r}")
        axioms = [item.strip() for item in match.group("axioms").split(",") if item.strip()]
        result[name] = axioms
    for match in NO_AXIOM_LINE.finditer(output):
        spans.append(match.span())
        name = _normalize_axiom_subject(match.group("name"))
        if not name or name in result:
            raise E3VerificationError(f"duplicate or empty axiom report for {name!r}")
        result[name] = []
    spans.sort()
    cursor = 0
    for start, end in spans:
        if start < cursor:
            raise E3VerificationError("overlapping axiom output")
        if output[cursor:start].strip():
            raise E3VerificationError(
                f"unexpected text in axiom audit output: {output[cursor:start].strip()!r}"
            )
        cursor = end
    if output[cursor:].strip():
        raise E3VerificationError(
            f"unexpected text in axiom audit output: {output[cursor:].strip()!r}"
        )
    return result


def validate_axioms(
    observed: dict[str, list[str]], expected_names: list[str], allowed: list[str]
) -> dict[str, list[str]]:
    if not expected_names:
        raise E3VerificationError("expected_names must not be empty")
    missing = sorted(set(expected_names) - set(observed))
    extra = sorted(set(observed) - set(expected_names))
    if missing or extra:
        raise E3VerificationError(f"axiom report names mismatch: missing={missing}, extra={extra}")
    allowed_set = set(allowed)
    for name in expected_names:
        unexpected = sorted(set(observed[name]) - allowed_set)
        if unexpected:
            raise E3VerificationError(f"{name} uses axioms outside the allowlist: {unexpected}")
    return observed


def audit_source(source: str, expected_names: list[str]) -> str:
    lines = "".join(f"#print axioms {name}\n" for name in expected_names)
    return source + "\n" + lines


def _run(
    name: str,
    argv: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_seconds: int,
    replacements: dict[str, str] | None = None,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> CommandResult:
    display_argv = []
    for item in argv:
        shown = item
        for old, new in (replacements or {}).items():
            shown = shown.replace(old, new)
        display_argv.append(shown)
    started = time.monotonic()
    try:
        proc = runner(
            argv,
            cwd=str(cwd),
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout_seconds,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise E3VerificationError(f"{name} timed out after {timeout_seconds}s") from exc
    return CommandResult(
        name=name,
        argv=argv,
        display_argv=display_argv,
        exit_code=proc.returncode,
        elapsed_ms=round((time.monotonic() - started) * 1000),
        stdout=proc.stdout or "",
        stderr=proc.stderr or "",
    )


def _require_success(result: CommandResult) -> None:
    if result.exit_code != 0:
        tail = (result.stderr or result.stdout or "")[-2000:]
        raise E3VerificationError(f"{result.name} failed (exit {result.exit_code}): {tail}")


def _command_receipt(result: CommandResult) -> dict[str, Any]:
    return {
        "name": result.name,
        "argv": result.display_argv,
        "cwd": "<mathlib-project>",
        "exit_code": result.exit_code,
        "elapsed_ms": result.elapsed_ms,
        "stdout_sha256": sha256_bytes(result.stdout.encode("utf-8")),
        "stderr_sha256": sha256_bytes(result.stderr.encode("utf-8")),
    }


def _check_toolchain(manifest: dict[str, Any], mathlib_project: Path) -> tuple[str, str]:
    toolchain_file = mathlib_project / "lean-toolchain"
    if not toolchain_file.is_file():
        raise E3VerificationError(f"missing {toolchain_file}")
    declared = toolchain_file.read_text(encoding="utf-8").strip()
    if declared != manifest["toolchain"]:
        raise E3VerificationError(
            f"lean-toolchain mismatch: got {declared!r}, expected {manifest['toolchain']!r}"
        )
    lake_manifest = _read_json(mathlib_project / "lake-manifest.json")
    mathlib = next(
        (item for item in lake_manifest.get("packages", []) if item.get("name") == "mathlib"),
        None,
    )
    if mathlib is None:
        raise E3VerificationError("mathlib is absent from lake-manifest.json")
    actual = mathlib.get("rev")
    if actual != manifest["mathlib_revision"]:
        raise E3VerificationError(
            f"Mathlib revision mismatch: got {actual!r}, expected {manifest['mathlib_revision']!r}"
        )
    if actual is None:
        raise E3VerificationError("Mathlib revision is not pinned")
    mathlib_checkout = mathlib_project / ".lake" / "packages" / "mathlib"
    if (mathlib_checkout / ".git").exists():
        checked_out = _git_head(mathlib_checkout)
        if checked_out is not None and checked_out != actual:
            raise E3VerificationError(
                f"Mathlib checkout {checked_out} differs from lake-manifest {actual}"
            )
    return declared, actual


def _download_source(manifest: dict[str, Any]) -> bytes:
    prefix = "https://github.com/"
    repo = manifest["source_repo"]
    if not repo.startswith(prefix):
        raise E3VerificationError("source_repo must be a GitHub URL")
    url = (
        "https://raw.githubusercontent.com/"
        f"{repo.removeprefix(prefix).removesuffix('.git')}/"
        f"{manifest['source_revision']}/{manifest['source_path']}"
    )
    request = urllib.request.Request(url, headers={"User-Agent": "ProofMesh-E3-consumer-verifier"})
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            data = response.read(MAX_SOURCE_BYTES + 1)
    except OSError as exc:
        raise E3VerificationError(
            f"cannot download the pinned provider source from {url}: {exc}; "
            "pass --source-file for an offline run"
        ) from exc
    if len(data) > MAX_SOURCE_BYTES:
        raise E3VerificationError(
            f"downloaded provider source exceeds {MAX_SOURCE_BYTES} bytes"
        )
    return data


def verify(
    manifest: dict[str, Any],
    mathlib_project: Path,
    *,
    manifest_path: Path | None = None,
    source_file: Path | None = None,
    main_site_repo: Path | None = None,
    expected_checker_sha256: str | None = None,
    timeout_seconds: int = 1800,
    work_dir: Path | None = None,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> dict[str, Any]:
    """Compile the pinned provider and consumer, then return a reviewable receipt."""
    mathlib_project = Path(mathlib_project).resolve()
    entry = snapshot_entry(manifest)
    rel_consumer, source = consumer_source(manifest)
    format_report = main_site_format_report(manifest, source)
    if not format_report["accepted"]:
        raise E3VerificationError("main-site format guard rejected the consumer: " + "; ".join(format_report["errors"]))
    public_report = (
        check_public_main_site_local_checker(
            Path(main_site_repo).resolve(),
            manifest,
            source,
            expected_checker_sha256=expected_checker_sha256,
        )
        if main_site_repo is not None
        else None
    )

    declared_toolchain, mathlib_revision = _check_toolchain(manifest, mathlib_project)
    lake = shutil.which("lake")
    if lake is None:
        raise E3VerificationError("lake was not found on PATH")
    base_env = os.environ.copy()
    base_env.pop("LEAN_PATH", None)

    temp_context = (
        tempfile.TemporaryDirectory(prefix="proofmesh-e3-") if work_dir is None else None
    )
    if temp_context is not None:
        work = Path(temp_context.name)
    else:
        work = Path(work_dir).resolve()
        work.mkdir(parents=True, exist_ok=True)
    assert temp_context is not None or work_dir is not None
    try:
        toolkit_root = work / "toolkit-src"
        source_rel = manifest.get("source_path")
        provider = _safe_rel_path(toolkit_root, source_rel, "source_path")
        if source_file is None:
            provider_bytes = _download_source(manifest)
        else:
            try:
                provider_bytes = Path(source_file).resolve().read_bytes()
            except OSError as exc:
                raise E3VerificationError(f"cannot read provider source: {exc}") from exc
            if len(provider_bytes) > MAX_SOURCE_BYTES:
                raise E3VerificationError(
                    f"provider source exceeds {MAX_SOURCE_BYTES} bytes"
                )
        if sha256_bytes(provider_bytes) != manifest["source_sha256"]:
            raise E3VerificationError("provider source SHA-256 does not match the manifest")
        provider.parent.mkdir(parents=True, exist_ok=True)
        provider.write_bytes(provider_bytes)

        module_name = _validate_module_name(manifest["module"], "manifest module")
        provider_root = (
            toolkit_root / "lean"
            if isinstance(source_rel, str) and source_rel.replace("\\", "/").startswith("lean/")
            else toolkit_root
        )
        build_root = work / "build"
        olean = _safe_rel_path(build_root, module_name.replace(".", "/") + ".olean", "olean")
        olean.parent.mkdir(parents=True, exist_ok=True)

        replacements = {
            lake: "lake",
            str(mathlib_project): "<mathlib-project>",
            str(work): "<work>",
            str(REPO_ROOT): "<repo>",
        }
        commands: list[CommandResult] = []
        version_cmd = _run(
            "lean_version",
            [lake, "env", "lean", "--version"],
            cwd=mathlib_project,
            env=base_env,
            timeout_seconds=timeout_seconds,
            replacements=replacements,
            runner=runner,
        )
        commands.append(version_cmd)
        _require_success(version_cmd)
        version_match = LEAN_VERSION.search(version_cmd.stdout)
        if version_match is None:
            raise E3VerificationError(f"cannot parse Lean version output: {version_cmd.stdout!r}")
        observed_version = version_match.group("version")
        observed_commit = version_match.group("commit")
        if observed_version != manifest["lean_version"] or observed_commit != manifest["lean_commit"]:
            raise E3VerificationError(
                "Lean version mismatch: "
                f"got {observed_version} ({observed_commit}), "
                f"expected {manifest['lean_version']} ({manifest['lean_commit']})"
            )

        compile_provider = _run(
            "compile_toolkit",
            [
                lake,
                "env",
                "lean",
                "-R",
                str(provider_root),
                "-o",
                str(olean),
                str(provider),
            ],
            cwd=mathlib_project,
            env=base_env,
            timeout_seconds=timeout_seconds,
            replacements=replacements,
            runner=runner,
        )
        commands.append(compile_provider)
        _require_success(compile_provider)
        if not olean.is_file():
            raise E3VerificationError("Lean exited zero but produced no toolkit .olean")

        staged_consumer = work / "E3VaughanConsumer.lean"
        staged_consumer.write_text(source, encoding="utf-8", newline="\n")
        consumer_env = base_env.copy()
        existing_lean_path = consumer_env.get("LEAN_PATH")
        consumer_env["LEAN_PATH"] = (
            f"{build_root}{os.pathsep}{existing_lean_path}"
            if existing_lean_path
            else str(build_root)
        )
        compile_consumer = _run(
            "compile_consumer",
            [lake, "env", "lean", str(staged_consumer)],
            cwd=mathlib_project,
            env=consumer_env,
            timeout_seconds=timeout_seconds,
            replacements=replacements,
            runner=runner,
        )
        commands.append(compile_consumer)
        _require_success(compile_consumer)

        audit_path = work / "E3VaughanConsumerAudit.lean"
        audit_path.write_text(
            audit_source(source, manifest["consumer"]["theorems"]),
            encoding="utf-8",
            newline="\n",
        )
        audit = _run(
            "audit_axioms",
            [lake, "env", "lean", "-DwarningAsError=true", str(audit_path)],
            cwd=mathlib_project,
            env=consumer_env,
            timeout_seconds=timeout_seconds,
            replacements=replacements,
            runner=runner,
        )
        commands.append(audit)
        _require_success(audit)
        if audit.stderr.strip():
            raise E3VerificationError(
                f"audit_axioms emitted unexpected stderr: {audit.stderr.strip()[-1000:]}"
            )
        observed_axioms = validate_axioms(
            parse_axiom_output(audit.stdout),
            manifest["consumer"]["theorems"],
            manifest["allowed_axioms"],
        )
        axiom_lines = [line for line in audit.stdout.splitlines() if line.strip()]
        receipt: dict[str, Any] = {
            "schema_version": 1,
            "kind": "proofmesh.e3.lean_consumer_receipt",
            "status": "passed",
            "generated_at": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
            "engine_commit": _git_head(REPO_ROOT),
            "manifest_sha256": sha256_file(Path(manifest_path) if manifest_path else DEFAULT_MANIFEST),
            "snapshot": {
                "path": manifest["snapshot_path"],
                "sha256": sha256_file(REPO_ROOT / manifest["snapshot_path"]),
                "revision": manifest["source_revision"],
                "entry_id": manifest["entry_id"],
                "entry_imports": list(entry.get("imports") or []),
            },
            "source": {
                "repo": manifest["source_repo"],
                "revision": manifest["source_revision"],
                "path": manifest["source_path"],
                "sha256": manifest["source_sha256"],
            },
            "toolchain": {
                "declared": declared_toolchain,
                "observed_version": observed_version,
                "observed_commit": observed_commit,
            },
            "mathlib": {
                "revision": mathlib_revision,
                "lake_manifest": "lake-manifest.json",
            },
            "consumer": {
                "fixture": rel_consumer,
                "sha256": manifest["consumer"]["sha256"],
                "theorems": list(manifest["consumer"]["theorems"]),
            },
            "main_site_format": {
                "local_guard": format_report,
                "public_checker": public_report,
                "boundary": "Static format only. No main-site lease, upload, proof-tree write or acceptance was performed.",
            },
            "commands": [_command_receipt(command) for command in commands],
            "axioms": observed_axioms,
            "axiom_lines": axiom_lines,
            "allowed_axioms": list(manifest["allowed_axioms"]),
        }
        return receipt
    finally:
        if temp_context is not None:
            temp_context.cleanup()


def _write_receipt(receipt: dict[str, Any], path: Path) -> None:
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(receipt, ensure_ascii=False, indent=2) + "\n", encoding="utf-8", newline="\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check", help="check the snapshot binding, fixture hash and static main-site format")
    check.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    run = sub.add_parser("verify", help="run the static check and real pinned Lean compilation/audit")
    run.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    run.add_argument("--mathlib-project", type=Path, required=True,
                     help="built Lean 4.36.0 project whose lake-manifest pins the E3 Mathlib revision")
    run.add_argument("--source-file", type=Path,
                     help="local pinned provider file; otherwise download it at the manifest revision")
    run.add_argument("--main-site-repo", type=Path,
                     help="optional goldbach-proofs checkout for its own local_check_proof")
    run.add_argument("--expected-checker-sha256",
                     help="optional 64-char lowercase hex SHA-256 pinning tools/goldbach.py before import")
    run.add_argument("--receipt", type=Path, help="write the JSON receipt here")
    run.add_argument("--timeout-seconds", type=int, default=1800)
    run.add_argument("--work-dir", type=Path, help="retain staged files and logs here")
    args = parser.parse_args(argv)

    manifest = load_manifest(args.manifest)
    if args.command == "check":
        snapshot_entry(manifest)
        rel, source = consumer_source(manifest)
        report = main_site_format_report(manifest, source)
        print(json.dumps({"consumer": rel, "main_site_format": report}, ensure_ascii=False, indent=2))
        return 0 if report["accepted"] else 1

    try:
        receipt = verify(
            manifest,
            args.mathlib_project,
            manifest_path=args.manifest,
            source_file=args.source_file,
            main_site_repo=args.main_site_repo,
            expected_checker_sha256=args.expected_checker_sha256,
            timeout_seconds=args.timeout_seconds,
            work_dir=args.work_dir,
        )
    except E3VerificationError as exc:
        print(f"E3 verification failed: {exc}", file=sys.stderr)
        return 1
    if args.receipt:
        _write_receipt(receipt, args.receipt)
    print(json.dumps(receipt, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
