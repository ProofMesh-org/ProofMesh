"""Offline toolkit catalogue validation, deterministic search and cross-task annotations."""

import json
import hashlib
import os
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

from proofmesh import cli
from proofmesh.db import ProofMeshDB
from proofmesh.rpc import tool_definition, tools_for_role
from proofmesh.service import ProofMeshService
from proofmesh.signatures import SignatureIndex
from proofmesh.toolkit_catalog import PAGE_BYTES, ToolkitCatalog, annotate_entry, json_bytes
from proofmesh.verifier import Verifier
from test_mcp_and_merger import http, rpc
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster, task


REVISION = "a" * 40


def catalog_payload():
    return dict(
        schema_version=1,
        revision=REVISION,
        source_repo="https://github.com/goldbach-proofs-resources/goldbach-grh-circle-toolkit",
        lean_toolchain="leanprover/lean4:v4.36.0",
        mathlib_rev="b" * 40,
        entries=[
            dict(kind="kit", id="AllowedKit", source_kind="lean", stage="harmonic",
                 pure_mathlib=True, axioms_ok=True, **{"import": "GoldbachToolkit.AllowedKit"},
                 imports=["Mathlib"], symbols=["GoldbachToolkit.allowedTheorem"],
                 summary="Abel summation and reciprocal tails"),
            dict(kind="kit", id="ReferenceOnlyKit", source_kind="lean", stage="sieve",
                 pure_mathlib=True, **{"import": "GoldbachToolkit.ReferenceOnlyKit"}, imports=["Mathlib"],
                 summary="Parity sieve reference implementation"),
            dict(kind="barrier", id="B01-parity-wall", category="parity-sieve", status="blocked",
                 title="Linear sieve parity barrier", summary="Linear sieve cannot break the parity obstruction.",
                 quantitative_barrier="The ratio is one at distribution level one.", tags=["sieve", "parity"]),
        ],
    )


def write_catalog(tmp_path):
    path = tmp_path / "toolkit.json"
    path.write_text(json.dumps(catalog_payload(), ensure_ascii=False), encoding="utf-8")
    return path


def test_catalog_search_is_bounded_filtered_and_deterministic(tmp_path):
    path = write_catalog(tmp_path)
    catalog = ToolkitCatalog(path)
    result = catalog.search("parity", limit=5)
    assert [entry["id"] for entry in result["entries"]] == ["B01-parity-wall", "ReferenceOnlyKit"]
    assert json_bytes(result) <= PAGE_BYTES
    assert catalog.search("parity", kind="barrier")["entries"][0]["id"] == "B01-parity-wall"
    assert catalog.search("Abel", stage="harmonic")["entries"][0]["id"] == "AllowedKit"
    assert catalog.search("toolkit", only_importable=True, limit=20) == catalog.search(
        "toolkit", only_importable=True, limit=20)
    assert catalog.search("does-not-exist")["entries"] == []
    with pytest.raises(ValueError):
        catalog.search("x", limit=21)


def test_catalog_and_signature_index_share_structural_local_path_rejection(tmp_path):
    payload = catalog_payload()
    payload["entries"][0]["summary"] = "Proofs are under /custom/private/workspace"
    path = tmp_path / "path.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    with pytest.raises(ValueError, match="local path"):
        ToolkitCatalog(path)
    index = tmp_path / "signatures.json"
    index.write_text(json.dumps(dict(revision="fixture", modules={
        "GoldbachToolkit.AllowedKit": [dict(name="allowedTheorem", type="True",
                                            docstring="built at C:\\\\private\\\\proof.lean"),
                                       dict(name="fraction", type="True", docstring="scaled by /2")]})), encoding="utf-8")
    rows = SignatureIndex(index).modules["GoldbachToolkit.AllowedKit"]
    assert rows[0][0]["name"] == "allowedTheorem" and "docstring" not in rows[0][0]
    assert rows[1][0]["docstring"] == "scaled by /2"


def test_catalog_page_stays_within_byte_budget(tmp_path):
    payload = catalog_payload()
    payload["entries"][0]["summary"] = "Abel " * 500
    path = tmp_path / "large.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    result = ToolkitCatalog(path).search("Abel", limit=1)
    assert json_bytes(result) <= PAGE_BYTES
    assert result["entries"][0]["id"] == "AllowedKit"


def test_compacted_catalog_pages_preserve_reuse_annotations_and_filters(tmp_path):
    large_text = "compacthit " + "\u754c" * 1200
    large_symbols = [f"DemoLemma{index}" + "\u754c" * 300 for index in range(10)]
    direct_module = "Conjectures.Demo.EvenSumBound.Helpers"
    reference_module = "Conjectures.Demo.EvenSumBound.Reference"
    unscoped_module = "Conjectures.Demo.EvenSumBound.Unscoped"
    payload = dict(
        schema_version=1,
        revision=REVISION,
        source_repo="https://example.invalid/demo-catalog",
        lean_toolchain="leanprover/lean4:v4.36.0",
        mathlib_rev=None,
        entries=[
            dict(kind="kit", id="A-Direct", stage="demo", summary=large_text,
                 **{"import": direct_module}, symbols=large_symbols),
            dict(kind="kit", id="B-Reference", stage="demo", summary=large_text,
                 **{"import": reference_module}, symbols=large_symbols),
            dict(kind="barrier", id="C-Barrier", category="demo", status="blocked",
                 title="Demo barrier", summary=large_text, toolkit_symbols=large_symbols),
            dict(kind="kit", id="D-NoTask", stage="demo", summary=large_text,
                 **{"import": unscoped_module}, symbols=large_symbols),
        ],
    )
    path = tmp_path / "large-catalog.json"
    path.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
    catalog = ToolkitCatalog(path)
    task_scope = dict(module_name="Conjectures.Demo.EvenSumBound", allowed_imports=[direct_module])
    indexed = {direct_module}
    verified = {direct_module}

    def annotate(entry, task=task_scope, coverage=None):
        if coverage is None:
            coverage = task is not None
        return annotate_entry(
            entry,
            task,
            signature_index_ready=lambda module: module in indexed,
            verifier_ready=(lambda module: module in verified) if coverage else None,
        )

    first = catalog.search("compacthit", task_id="scope", limit=4,
                           annotate=lambda entry: annotate(entry))
    second = catalog.search("compacthit", task_id="scope", limit=4, offset=1,
                            annotate=lambda entry: annotate(entry))
    third = catalog.search("compacthit", task_id="scope", limit=4, offset=2,
                           annotate=lambda entry: annotate(entry))
    assert [page["entries"][0]["id"] for page in (first, second, third)] == [
        "A-Direct", "B-Reference", "C-Barrier"
    ]
    assert [page["next_offset"] for page in (first, second, third)] == [1, 2, 3]
    for page in (first, second, third):
        assert page["entries"][0]["compacted"] is True
        assert json_bytes(page) <= PAGE_BYTES

    direct = first["entries"][0]
    assert direct["importable_in_task"] is True
    assert direct["signature_index_ready"] is True
    assert direct["verifier_ready_observed"] is True
    assert direct["verifier_ready"] is True
    assert direct["reuse_mode"] == "direct_import"

    reference = second["entries"][0]
    assert reference["importable_in_task"] is False
    assert reference["signature_index_ready"] is False
    assert reference["verifier_ready_observed"] is True
    assert reference["verifier_ready"] is False
    assert reference["reuse_mode"] == "reference_or_request_import"
    assert third["entries"][0]["reuse_mode"] == "barrier_warning"

    filtered = catalog.search("compacthit", task_id="scope", only_importable=True, limit=4,
                              annotate=lambda entry: annotate(entry))
    assert [entry["id"] for entry in filtered["entries"]] == ["A-Direct"]
    assert filtered["entries"][0]["reuse_mode"] == "direct_import"
    assert filtered["next_offset"] is None
    assert json_bytes(filtered) <= PAGE_BYTES

    unobserved = catalog.search("A-Direct", task_id="scope",
                                annotate=lambda entry: annotate(entry, coverage=False))
    unobserved_entry = unobserved["entries"][0]
    assert unobserved_entry["importable_in_task"] is True
    assert unobserved_entry["signature_index_ready"] is True
    assert unobserved_entry["verifier_ready_observed"] is False
    assert unobserved_entry["verifier_ready"] is False
    assert unobserved_entry["reuse_mode"] == "reference_or_request_import"
    assert json_bytes(unobserved) <= PAGE_BYTES

    no_task = catalog.search("D-NoTask", annotate=lambda entry: annotate(entry, task=None))
    no_task_entry = no_task["entries"][0]
    assert no_task_entry["importable_in_task"] is False
    assert no_task_entry["signature_index_ready"] is False
    assert no_task_entry["verifier_ready_observed"] is False
    assert no_task_entry["verifier_ready"] is False
    assert no_task_entry["reuse_mode"] == "reference_or_request_import"
    assert json_bytes(no_task) <= PAGE_BYTES


def test_task_scope_distinguishes_direct_import_reference_and_barrier(tmp_path):
    catalog_path = write_catalog(tmp_path)
    index_path = tmp_path / "signatures.json"
    index_path.write_text(json.dumps(dict(
        revision="fixture",
        modules={"GoldbachToolkit.AllowedKit": [dict(name="allowedTheorem", type="True")]},
    )), encoding="utf-8")
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        service = ProofMeshService(db, Verifier("mock"), toolkit_catalog=catalog_path,
                                   import_signature_index=index_path)
        service.create_task(**task("scope"), allowed_imports=["GoldbachToolkit.AllowedKit"])
        results = service.search_toolkit_catalog("toolkit", task_id="scope", limit=20)
        assert json_bytes(results) <= PAGE_BYTES
        entries = {entry["id"]: entry for entry in results["entries"]}
        assert entries["AllowedKit"]["importable_in_task"] is True
        assert entries["AllowedKit"]["verifier_ready"] is True
        assert entries["AllowedKit"]["verifier_ready_observed"] is True
        assert entries["AllowedKit"]["signature_index_ready"] is True
        assert entries["AllowedKit"]["reuse_mode"] == "direct_import"
        assert entries["ReferenceOnlyKit"]["importable_in_task"] is False
        assert entries["ReferenceOnlyKit"]["reuse_mode"] == "reference_or_request_import"
        barrier = service.search_toolkit_catalog("parity", task_id="scope", kind="barrier")
        assert barrier["entries"][0]["reuse_mode"] == "barrier_warning"
        filtered = service.search_toolkit_catalog("toolkit", task_id="scope", only_importable=True, limit=20)
        assert [entry["id"] for entry in filtered["entries"]] == ["AllowedKit"]

        # Direct import follows the task whitelist plus verifier coverage; signature lookup is informational.
        service.create_task(**task("compile_ready_no_index"),
                            allowed_imports=["GoldbachToolkit.ReferenceOnlyKit"])
        compile_ready = service.search_toolkit_catalog("ReferenceOnly", task_id="compile_ready_no_index")
        item = compile_ready["entries"][0]
        assert item["verifier_ready"] is True and item["signature_index_ready"] is False
        assert item["verifier_ready_observed"] is True
        assert item["reuse_mode"] == "direct_import"


def test_unconfigured_catalog_is_nonfatal(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        result = service.search_toolkit_catalog("parity")
        assert result["available"] is False and result["entries"] == []
        assert "--toolkit-catalog" in result["hint"]


def test_mcp_schema_http_and_cli_routes_are_available_to_all_roles(tmp_path, capsys):
    path = write_catalog(tmp_path)
    keys, tokens = roster(owner="planner", prover="prover")
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        service = ProofMeshService(db, Verifier("mock"), toolkit_catalog=path)
        assert "search_toolkit_catalog" in tools_for_role("prover")
        schema = tool_definition("search_toolkit_catalog")["inputSchema"]["properties"]
        assert tool_definition("search_toolkit_catalog")["inputSchema"]["required"] == ["query"]
        assert schema["kind"]["enum"] == ["kit", "barrier"]
        assert schema["only_importable"]["type"] == "boolean"
        with team_server(service, tokens) as base:
            status, body = http(base, "/api/toolkit/search?query=parity&limit=2", token=keys["prover"])
            assert status == 200 and json.loads(body)["available"] is True
            reply = json.loads(http(base, "/mcp", rpc("tools/call", {"name": "search_toolkit_catalog",
                                                               "arguments": {"query": "barrier"}}),
                                    token=keys["prover"])[1])
            assert reply["result"]["isError"] is False
            command_result = json.loads(http(base, "/api/toolkit/search?query=parity", token=keys["prover"])[1])
            assert command_result["entries"][0]["id"] == "B01-parity-wall"


def test_builder_is_deterministic_and_runtime_compatible(tmp_path):
    root = tmp_path / "toolkit"
    (root / "docs").mkdir(parents=True)
    (root / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    source = dict(schema_version=1, entries=[dict(
        id="AbelKit", kind="lean", stage="harmonic", summary="Abel summation",
        path="lean/Goldbach/AbelKit.lean", **{"import": "Goldbach.AbelKit"}, imports=["Mathlib"],
        symbols=["Goldbach.Abel.summary"])])
    barriers = dict(schema_version=1, entries=[dict(
        id="P01", category="parity", status="blocked", title="Parity wall",
        summary="A parity obstruction", quantitative_barrier="factor two", tags=["parity"])])
    (root / "docs/tool_catalog.json").write_text(json.dumps(source), encoding="utf-8")
    (root / "docs/route_barriers_2026.json").write_text(json.dumps(barriers), encoding="utf-8")
    first, second = tmp_path / "first.json", tmp_path / "second.json"
    command = [sys.executable, "scripts/build_toolkit_catalog.py", "--toolkit-dir", str(root),
               "--revision", REVISION, "--source-repo", "https://example.invalid/toolkit"]
    subprocess.run([*command, "--out", str(first)], check=True, cwd=Path(__file__).parents[1])
    subprocess.run([*command, "--out", str(second)], check=True, cwd=Path(__file__).parents[1])
    assert first.read_bytes() == second.read_bytes()
    catalog = ToolkitCatalog(first)
    assert catalog.search("Abel")["entries"][0]["pure_mathlib"] is True
    assert catalog.search("wall", kind="barrier")["entries"][0]["id"] == "P01"


def _toolkit_git_checkout(root, *, nested=False):
    toolkit_root = root / "toolkit" if nested else root
    (toolkit_root / "docs").mkdir(parents=True)
    (toolkit_root / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    (toolkit_root / "docs/tool_catalog.json").write_text(json.dumps({
        "schema_version": 1,
        "entries": [{"id": "DemoKit", "kind": "lean", "stage": "demo",
                     "summary": "Public toy kit", "path": "Demo/Kit.lean",
                     "import": "Conjectures.Demo.Kit", "imports": ["Mathlib"]}],
    }), encoding="utf-8")
    (toolkit_root / "docs/route_barriers_2026.json").write_text(
        json.dumps({"schema_version": 1, "entries": []}), encoding="utf-8")
    subprocess.run(["git", "init", str(root)], check=True, capture_output=True, text=True)
    subprocess.run(["git", "-C", str(root), "add", "."], check=True, capture_output=True, text=True)
    subprocess.run(["git", "-C", str(root), "-c", "user.name=ProofMesh tests",
                    "-c", "user.email=tests@example.invalid", "commit", "-m", "toy catalogue"],
                   check=True, capture_output=True, text=True)
    revision = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"],
                                       text=True).strip()
    return toolkit_root, revision


@pytest.mark.parametrize("confirmation", ["revision", "allow-dirty"])
def test_dirty_builder_requires_both_revision_and_allow_dirty(tmp_path, confirmation):
    root, revision = _toolkit_git_checkout(tmp_path / "toolkit")
    catalogue_path = root / "docs/tool_catalog.json"
    catalogue = json.loads(catalogue_path.read_text(encoding="utf-8"))
    catalogue["entries"][0]["summary"] = "Uncommitted public toy edit"
    catalogue_path.write_text(json.dumps(catalogue), encoding="utf-8")
    output = tmp_path / "existing.json"
    output.write_text("keep existing output\n", encoding="utf-8")
    command = [sys.executable, "scripts/build_toolkit_catalog.py", "--toolkit-dir", str(root),
               "--out", str(output)]
    if confirmation == "revision":
        command.extend(["--revision", revision])
    else:
        command.append("--allow-dirty")

    result = subprocess.run(command, cwd=Path(__file__).parents[1], text=True, capture_output=True)

    assert result.returncode == 2
    assert "dirty" in result.stderr.lower()
    assert output.read_text(encoding="utf-8") == "keep existing output\n"


def test_dirty_builder_accepts_revision_with_allow_dirty(tmp_path):
    root, revision = _toolkit_git_checkout(tmp_path / "toolkit")
    catalogue_path = root / "docs/tool_catalog.json"
    catalogue = json.loads(catalogue_path.read_text(encoding="utf-8"))
    catalogue["entries"][0]["summary"] = "Uncommitted public toy edit"
    catalogue_path.write_text(json.dumps(catalogue), encoding="utf-8")
    output = tmp_path / "catalogue.json"

    subprocess.run([sys.executable, "scripts/build_toolkit_catalog.py", "--toolkit-dir", str(root),
                    "--out", str(output), "--revision", revision, "--allow-dirty"],
                   cwd=Path(__file__).parents[1], check=True, capture_output=True, text=True)

    assert json.loads(output.read_text(encoding="utf-8"))["revision"] == revision


def test_clean_builder_defaults_to_git_head(tmp_path):
    root, revision = _toolkit_git_checkout(tmp_path / "toolkit")
    output = tmp_path / "catalogue.json"

    subprocess.run([sys.executable, "scripts/build_toolkit_catalog.py", "--toolkit-dir", str(root),
                    "--out", str(output)],
                   cwd=Path(__file__).parents[1], check=True, capture_output=True, text=True)

    assert json.loads(output.read_text(encoding="utf-8"))["revision"] == revision


@pytest.mark.parametrize("dirty", [False, True])
@pytest.mark.parametrize("with_revision", [False, True])
@pytest.mark.parametrize("allow_dirty", [False, True])
def test_nested_toolkit_worktree_dirty_provenance(tmp_path, dirty, with_revision, allow_dirty):
    repo = tmp_path / "repo"
    root, revision = _toolkit_git_checkout(repo, nested=True)
    if dirty:
        catalogue_path = root / "docs/tool_catalog.json"
        catalogue = json.loads(catalogue_path.read_text(encoding="utf-8"))
        catalogue["entries"][0]["summary"] = "Modified public toy entry"
        catalogue_path.write_text(json.dumps(catalogue), encoding="utf-8")

    output = tmp_path / "catalogue.json"
    command = [sys.executable, "scripts/build_toolkit_catalog.py", "--toolkit-dir", str(root),
               "--out", str(output), "--source-repo", "https://example.invalid/toolkit"]
    if with_revision:
        command.extend(["--revision", revision])
    if allow_dirty:
        command.append("--allow-dirty")

    result = subprocess.run(command, cwd=Path(__file__).parents[1], text=True, capture_output=True)

    accepted = not dirty or (with_revision and allow_dirty)
    if accepted:
        assert result.returncode == 0, result.stderr
        assert json.loads(output.read_text(encoding="utf-8"))["revision"] == revision
    else:
        assert result.returncode == 2
        assert "dirty" in result.stderr.lower()
        assert not output.exists()


def test_builder_accepts_exported_directory_with_explicit_revision(tmp_path):
    root = tmp_path / "export"
    (root / "docs").mkdir(parents=True)
    (root / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    (root / "docs/tool_catalog.json").write_text(json.dumps({
        "schema_version": 1,
        "entries": [{"id": "DemoKit", "kind": "lean", "stage": "demo",
                     "summary": "Public toy kit", "path": "Demo/Kit.lean",
                     "import": "Conjectures.Demo.Kit", "imports": ["Mathlib"]}],
    }), encoding="utf-8")
    (root / "docs/route_barriers_2026.json").write_text(
        json.dumps({"schema_version": 1, "entries": []}), encoding="utf-8")
    output = tmp_path / "catalogue.json"

    result = subprocess.run([sys.executable, "scripts/build_toolkit_catalog.py",
                             "--toolkit-dir", str(root), "--out", str(output),
                             "--revision", REVISION, "--source-repo",
                             "https://example.invalid/export"],
                            cwd=Path(__file__).parents[1], text=True, capture_output=True)

    assert result.returncode == 0, result.stderr
    assert json.loads(output.read_text(encoding="utf-8"))["revision"] == REVISION

@pytest.mark.parametrize("invalid_case", [
    "oversized_summary",
    "invalid_import",
    "invalid_source_repo",
    "invalid_toolchain",
    "empty_entries",
    "too_many_entries",
])
def test_builder_rejects_catalogs_the_host_would_reject_without_replacing_output(tmp_path, invalid_case):
    root = tmp_path / "toolkit"
    (root / "docs").mkdir(parents=True)
    (root / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    entry = dict(id="AbelKit", kind="lean", stage="harmonic", summary="Abel summation",
                 path="lean/AbelKit.lean", **{"import": "Goldbach.AbelKit"}, imports=["Mathlib"])
    barrier = dict(id="P01", category="parity", status="blocked", title="Parity wall",
                   summary="A parity obstruction")
    source_entries = [entry]
    barrier_entries = [barrier]
    source_repo = "https://example.invalid/toolkit"
    lean_toolchain = None
    if invalid_case == "oversized_summary":
        entry["summary"] = "x" * 4097
    elif invalid_case == "invalid_import":
        entry["import"] = "not a Lean module"
    elif invalid_case == "invalid_source_repo":
        source_repo = "https://"
    elif invalid_case == "invalid_toolchain":
        lean_toolchain = "leanprover/lean4:v4.36.0\ninvalid"
    elif invalid_case == "empty_entries":
        source_entries, barrier_entries = [], []
    elif invalid_case == "too_many_entries":
        source_entries = [dict(entry, id=f"Kit{index}") for index in range(2048)]
        barrier_entries = [dict(barrier, id="P01")]
    (root / "docs/tool_catalog.json").write_text(
        json.dumps(dict(schema_version=1, entries=source_entries)), encoding="utf-8")
    (root / "docs/route_barriers_2026.json").write_text(
        json.dumps(dict(schema_version=1, entries=barrier_entries)), encoding="utf-8")
    output = tmp_path / "catalog.json"
    output.write_text("previous valid catalog", encoding="utf-8")
    command = [sys.executable, "scripts/build_toolkit_catalog.py", "--toolkit-dir", str(root),
               "--revision", REVISION, "--source-repo", source_repo, "--out", str(output)]
    if lean_toolchain is not None:
        command.extend(["--lean-toolchain", lean_toolchain])

    process = subprocess.run(command, cwd=Path(__file__).parents[1], text=True, capture_output=True)

    assert process.returncode != 0
    assert output.read_text(encoding="utf-8") == "previous valid catalog"


def test_local_cli_is_read_only_and_never_infers_verifier_coverage(tmp_path, capsys):
    path = write_catalog(tmp_path)
    database = tmp_path / "board.db"
    with closing(ProofMeshDB(database)) as db:
        service = ProofMeshService(db, Verifier("mock"), toolkit_catalog=path)
        service.create_task(**task("scope"), allowed_imports=["GoldbachToolkit.AllowedKit"])
    before = hashlib.sha256(database.read_bytes()).digest()
    assert cli.main(["search-toolkit", "Abel", "--db", str(database), "--task-id", "scope",
                     "--toolkit-catalog", str(path), "--json"]) == 0
    output = json.loads(capsys.readouterr().out)
    assert hashlib.sha256(database.read_bytes()).digest() == before
    entry = output["entries"][0]
    assert entry["id"] == "AllowedKit"
    assert entry["verifier_ready"] is False and entry["verifier_ready_observed"] is False
    assert entry["reuse_mode"] == "reference_or_request_import"


def test_local_cli_read_only_mode_does_not_create_or_migrate_database(tmp_path, capsys):
    path = write_catalog(tmp_path)
    database = tmp_path / "empty.db"
    sqlite3.connect(database).close()
    before = database.read_bytes()
    assert cli.main(["search-toolkit", "Abel", "--db", str(database),
                     "--toolkit-catalog", str(path), "--json"]) == 0
    result = json.loads(capsys.readouterr().out)
    assert database.read_bytes() == before
    assert result["entries"][0]["id"] == "AllowedKit"


def test_local_stdio_accepts_optional_catalog_configuration(tmp_path):
    path = write_catalog(tmp_path)
    database = tmp_path / "stdio.db"
    with closing(ProofMeshDB(database)) as db:
        service = ProofMeshService(db, Verifier("mock"), toolkit_catalog=path)
        service.create_task(**task("scope"), allowed_imports=["GoldbachToolkit.AllowedKit"])
    request = dict(jsonrpc="2.0", id=1, method="tools/call", params=dict(
        name="search_toolkit_catalog", arguments=dict(query="Abel", task_id="scope")))
    process = subprocess.run(
        [sys.executable, "-m", "proofmesh.mcp_stdio", "--db", str(database),
         "--verifier-backend", "mock", "--toolkit-catalog", str(path)],
        input=json.dumps(request) + "\n", text=True, capture_output=True, check=True, timeout=15,
        env={**os.environ, "PROOFMESH_TOOLKIT_CATALOG": ""},
    )
    reply = json.loads(process.stdout)
    result = json.loads(reply["result"]["content"][0]["text"])
    entry = result["entries"][0]
    assert result["available"] is True and entry["kind"] == "kit"
    assert entry["verifier_ready"] is False and entry["verifier_ready_observed"] is False
    assert entry["reuse_mode"] == "reference_or_request_import"
