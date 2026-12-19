"""Cross-platform contract & reference CLI tests for Lab Runner Contract v1 (#954 / #877).

Runs with Python stdlib + pytest only (zero extra dependencies required in CI).
When ``jsonschema`` is installed, every schema check is additionally verified
with ``jsonschema.Draft202012Validator``.
"""

from __future__ import annotations

import copy
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parents[1]
CONTRACT_DIR = ROOT / "contracts" / "runner-v1"
JOB_SCHEMA_PATH = CONTRACT_DIR / "job.schema.json"
RESULT_SCHEMA_PATH = CONTRACT_DIR / "result.schema.json"
RUNNER_PATH = CONTRACT_DIR / "reference_runner.py"
EXAMPLES_DIR = CONTRACT_DIR / "examples"


def _load_runner_module():
    spec = importlib.util.spec_from_file_location("runner_v1_reference", RUNNER_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _load_json(path: Path) -> Any:
    return json.loads(path.read_text(encoding="utf-8"))


def _resolve_ref(root_schema: dict[str, Any], ref: str) -> dict[str, Any]:
    assert ref.startswith("#/"), f"unsupported $ref: {ref}"
    node: Any = root_schema
    for part in ref[2:].split("/"):
        node = node[part]
    assert isinstance(node, dict)
    return node


def _matches_json_type(instance: Any, expected_type: str) -> bool:
    if expected_type == "object":
        return isinstance(instance, dict)
    if expected_type == "array":
        return isinstance(instance, list)
    if expected_type == "string":
        return isinstance(instance, str)
    if expected_type == "boolean":
        return isinstance(instance, bool)
    if expected_type == "null":
        return instance is None
    if expected_type == "integer":
        return isinstance(instance, int) and not isinstance(instance, bool)
    if expected_type == "number":
        return (
            isinstance(instance, (int, float))
            and not isinstance(instance, bool)
            and math.isfinite(instance)
        )
    raise AssertionError(f"unsupported schema type: {expected_type}")


def _eval_schema(
    instance: Any,
    schema: dict[str, Any],
    root_schema: dict[str, Any],
    path: str = "$",
) -> list[str]:
    """Evaluate a Draft 2020-12 JSON Schema subset directly against the schema files."""
    errors: list[str] = []
    if "$ref" in schema:
        target = _resolve_ref(root_schema, schema["$ref"])
        errors.extend(_eval_schema(instance, target, root_schema, path))

    if "type" in schema:
        expected = schema["type"]
        allowed = [expected] if isinstance(expected, str) else expected
        if not any(_matches_json_type(instance, t) for t in allowed):
            errors.append(f"{path}: expected type {expected}, got {type(instance).__name__}")
            return errors

    if "const" in schema:
        expected = schema["const"]
        if type(instance) is not type(expected) or instance != expected:
            errors.append(f"{path}: expected const {expected!r}, got {instance!r}")

    if "enum" in schema:
        matched = any(
            type(instance) is type(opt) and instance == opt for opt in schema["enum"]
        )
        if not matched:
            errors.append(f"{path}: value {instance!r} not in enum {schema['enum']!r}")

    if isinstance(instance, str):
        if "minLength" in schema and len(instance) < schema["minLength"]:
            errors.append(f"{path}: length {len(instance)} < minLength {schema['minLength']}")
        if "maxLength" in schema and len(instance) > schema["maxLength"]:
            errors.append(f"{path}: length {len(instance)} > maxLength {schema['maxLength']}")
        if "pattern" in schema:
            # Emulate ECMA-262 regex '$' (end-of-string only, never before trailing '\n').
            pat = schema["pattern"]
            if pat.startswith("^") and pat.endswith("$"):
                pat = r"\A" + pat[1:-1] + r"\Z"
            if re.search(pat, instance) is None:
                errors.append(f"{path}: {instance!r} does not match {schema['pattern']!r}")

    if isinstance(instance, (int, float)) and not isinstance(instance, bool):
        if "minimum" in schema and instance < schema["minimum"]:
            errors.append(f"{path}: {instance} < minimum {schema['minimum']}")
        if "maximum" in schema and instance > schema["maximum"]:
            errors.append(f"{path}: {instance} > maximum {schema['maximum']}")
        if "exclusiveMinimum" in schema and instance <= schema["exclusiveMinimum"]:
            errors.append(f"{path}: {instance} <= exclusiveMinimum {schema['exclusiveMinimum']}")

    if isinstance(instance, list):
        if "maxItems" in schema and len(instance) > schema["maxItems"]:
            errors.append(f"{path}: len {len(instance)} > maxItems {schema['maxItems']}")
        if "items" in schema:
            for idx, item in enumerate(instance):
                errors.extend(_eval_schema(item, schema["items"], root_schema, f"{path}[{idx}]"))

    if isinstance(instance, dict):
        for req in schema.get("required", []):
            if req not in instance:
                errors.append(f"{path}: missing required key {req!r}")
        for key, deps in schema.get("dependentRequired", {}).items():
            if key in instance:
                for dep in deps:
                    if dep not in instance:
                        errors.append(f"{path}: key {key!r} requires {dep!r}")
        props = schema.get("properties", {})
        for key, subschema in props.items():
            if key in instance:
                errors.extend(_eval_schema(instance[key], subschema, root_schema, f"{path}.{key}"))
        addl = schema.get("additionalProperties", True)
        for key, val in instance.items():
            if key in props:
                continue
            if addl is False:
                errors.append(f"{path}: additional property {key!r} forbidden")
            elif isinstance(addl, dict):
                errors.extend(_eval_schema(val, addl, root_schema, f"{path}.{key}"))

    for idx, subschema in enumerate(schema.get("allOf", [])):
        errors.extend(_eval_schema(instance, subschema, root_schema, f"{path}.allOf[{idx}]"))

    if "if" in schema:
        if_errors = _eval_schema(instance, schema["if"], root_schema, f"{path}.if")
        if not if_errors and "then" in schema:
            errors.extend(_eval_schema(instance, schema["then"], root_schema, f"{path}.then"))

    return errors


def _validate_with_schema(
    instance: Any,
    schema: dict[str, Any],
    *,
    check_jsonschema_parity: bool = True,
) -> list[str]:
    errors = _eval_schema(instance, schema, schema)
    if check_jsonschema_parity and importlib.util.find_spec("jsonschema") is not None:
        from jsonschema import Draft202012Validator  # type: ignore[import-not-found]

        validator = Draft202012Validator(schema)
        js_errors = [err.message for err in validator.iter_errors(instance)]
        assert bool(errors) == bool(js_errors), (
            f"stdlib evaluator ({errors}) disagreed with jsonschema ({js_errors})"
        )
    return errors


def _run_cli(*args: str, timeout: float = 30.0) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["PYTHONUTF8"] = "1"
    return subprocess.run(
        [sys.executable, str(RUNNER_PATH), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=timeout,
    )


def test_schemas_are_valid_draft_2020_12_and_strict():
    job_schema = _load_json(JOB_SCHEMA_PATH)
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    for path, schema in ((JOB_SCHEMA_PATH, job_schema), (RESULT_SCHEMA_PATH, result_schema)):
        assert b"\r\n" not in path.read_bytes(), f"{path} must use LF line endings"
        assert schema["$schema"] == "https://json-schema.org/draft/2020-12/schema"
        assert schema["type"] == "object"
        assert schema["additionalProperties"] is False
        for def_val in schema.get("$defs", {}).values():
            if "pattern" in def_val:
                re.compile(def_val["pattern"])

    assert set(job_schema["required"]) == {
        "schema_version",
        "job_id",
        "runner_kind",
        "params",
        "timeout_secs",
        "resource_limits",
    }
    assert set(result_schema["required"]) == {
        "schema_version",
        "job_id",
        "runner_kind",
        "ok",
        "verdict",
        "failure_class",
        "trusted_execution",
        "config_sha256",
        "result_sha256",
        "metrics",
        "artifacts",
        "diagnostics",
    }
    assert len(result_schema["allOf"]) == 4

    if importlib.util.find_spec("jsonschema") is not None:
        from jsonschema import Draft202012Validator  # type: ignore[import-not-found]

        Draft202012Validator.check_schema(job_schema)
        Draft202012Validator.check_schema(result_schema)


def test_golden_examples_validate_against_schemas_and_cli():
    runner = _load_runner_module()
    job_schema = _load_json(JOB_SCHEMA_PATH)
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    for stem in ("probe", "lean4"):
        job_path = EXAMPLES_DIR / f"{stem}-job.json"
        res_path = EXAMPLES_DIR / f"{stem}-result.json"
        assert b"\r\n" not in job_path.read_bytes(), f"{job_path} must use LF"
        assert b"\r\n" not in res_path.read_bytes(), f"{res_path} must use LF"

        job = _load_json(job_path)
        res = _load_json(res_path)

        assert _validate_with_schema(job, job_schema) == []
        assert _validate_with_schema(res, result_schema) == []
        assert runner.validate_job(job) == []
        assert runner.validate_result(res, verify_digest=True) == []
        assert res["config_sha256"] == runner.compute_config_sha256(job)
        assert res["result_sha256"] == runner.compute_result_sha256(res)

        proc_job = _run_cli("--validate-job", str(job_path))
        assert proc_job.returncode == 0, proc_job.stderr
        assert res["config_sha256"] in proc_job.stdout

        proc_res = _run_cli("--validate-result", str(res_path))
        assert proc_res.returncode == 0, proc_res.stderr
        assert res["result_sha256"] in proc_res.stdout


def test_reference_runner_probe_e2e_deterministic(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)
    golden = _load_json(EXAMPLES_DIR / "probe-result.json")

    runs = []
    for idx in (1, 2):
        out_path = tmp_path / f"probe-result-{idx}.json"
        art_dir = tmp_path / f"probe-artifacts-{idx}"
        proc = _run_cli(
            "--job",
            str(EXAMPLES_DIR / "probe-job.json"),
            "--out",
            str(out_path),
            "--artifacts-dir",
            str(art_dir),
        )
        assert proc.returncode == 0, proc.stderr
        raw_out = out_path.read_bytes()
        assert b"\r\n" not in raw_out
        doc = json.loads(raw_out.decode("utf-8"))
        assert _validate_with_schema(doc, result_schema) == []
        assert runner.validate_result(doc, verify_digest=True) == []
        assert doc["ok"] is True
        assert doc["verdict"] == "passed"
        assert doc["failure_class"] is None
        assert doc["trusted_execution"] is True
        assert doc["config_sha256"] == golden["config_sha256"]
        assert doc["result_sha256"] == golden["result_sha256"]

        # Verify artifact content matches recorded digest and size byte-for-byte.
        assert len(doc["artifacts"]) == 1
        art = doc["artifacts"][0]
        art_file = art_dir / art["name"]
        assert art_file.is_file()
        art_bytes = art_file.read_bytes()
        assert b"\r\n" not in art_bytes
        assert len(art_bytes) == art["bytes"]
        assert runner.sha256_bytes(art_bytes) == art["sha256"]

        normalized = copy.deepcopy(doc)
        normalized["metrics"]["duration_ms"] = 0
        assert normalized == golden
        runs.append((doc, art_bytes))

    assert runs[0][0]["result_sha256"] == runs[1][0]["result_sha256"]
    assert runs[0][1] == runs[1][1]

    # Running without --artifacts-dir emits artifacts=[] with valid self-consistent digest.
    no_art_out = tmp_path / "probe-no-artifacts.json"
    proc_no_art = _run_cli(
        "--job", str(EXAMPLES_DIR / "probe-job.json"), "--out", str(no_art_out)
    )
    assert proc_no_art.returncode == 0, proc_no_art.stderr
    doc_no_art = _load_json(no_art_out)
    assert doc_no_art["artifacts"] == []
    assert _validate_with_schema(doc_no_art, result_schema) == []
    assert runner.validate_result(doc_no_art, verify_digest=True) == []


def test_reference_runner_lean4_offline_never_forges_passed(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)
    golden = _load_json(EXAMPLES_DIR / "lean4-result.json")

    out_path = tmp_path / "lean4-result.json"
    art_dir = tmp_path / "lean4-artifacts"
    proc = _run_cli(
        "--job",
        str(EXAMPLES_DIR / "lean4-job.json"),
        "--out",
        str(out_path),
        "--artifacts-dir",
        str(art_dir),
    )
    assert proc.returncode == 0, proc.stderr
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "not_run"
    assert doc["failure_class"] is None
    assert doc["trusted_execution"] is False
    assert doc["config_sha256"] == golden["config_sha256"]
    assert doc["result_sha256"] == golden["result_sha256"]

    art = doc["artifacts"][0]
    art_bytes = (art_dir / art["name"]).read_bytes()
    assert len(art_bytes) == art["bytes"]
    assert runner.sha256_bytes(art_bytes) == art["sha256"]

    normalized = copy.deepcopy(doc)
    normalized["metrics"]["duration_ms"] = 0
    assert normalized == golden

    # Attempted pass-override params MUST still produce not_run and trusted_execution=false.
    tampered_job = _load_json(EXAMPLES_DIR / "lean4-job.json")
    tampered_job["params"]["force_pass"] = True
    tampered_job["params"]["trusted_execution"] = True
    tampered_job_path = tmp_path / "lean4-force-pass.json"
    tampered_job_path.write_text(json.dumps(tampered_job), encoding="utf-8")
    tampered_out = tmp_path / "lean4-force-pass-result.json"
    proc2 = _run_cli("--job", str(tampered_job_path), "--out", str(tampered_out))
    assert proc2.returncode == 0, proc2.stderr
    doc2 = _load_json(tampered_out)
    assert doc2["ok"] is False
    assert doc2["verdict"] == "not_run"
    assert doc2["trusted_execution"] is False
    assert _validate_with_schema(doc2, result_schema) == []


def test_reference_runner_probe_counterexample_returns_proof_rejected(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    job = _load_json(EXAMPLES_DIR / "probe-job.json")
    job["job_id"] = "job-probe-counterexample"
    job["params"]["require_min_representations"] = 500
    job_path = tmp_path / "counterexample-job.json"
    job_path.write_text(json.dumps(job), encoding="utf-8")
    out_path = tmp_path / "counterexample-result.json"

    proc = _run_cli("--job", str(job_path), "--out", str(out_path))
    assert proc.returncode == 1
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "failed"
    assert doc["failure_class"] == "proof_rejected"
    assert doc["trusted_execution"] is True
    assert doc["summary"]["all_satisfied"] is False
    assert doc["summary"]["first_counterexample"] == 1000


def test_reference_runner_custom_runner_kind_returns_environment_fault(tmp_path: Path):
    runner = _load_runner_module()
    job_schema = _load_json(JOB_SCHEMA_PATH)
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    job = _load_json(EXAMPLES_DIR / "probe-job.json")
    job["runner_kind"] = "sympy_cas"
    job["params"] = {"expr": "x^2 - 1"}
    assert _validate_with_schema(job, job_schema) == []
    assert runner.validate_job(job) == []

    job_path = tmp_path / "custom-kind-job.json"
    job_path.write_text(json.dumps(job), encoding="utf-8")
    out_path = tmp_path / "custom-kind-result.json"
    proc = _run_cli("--job", str(job_path), "--out", str(out_path))
    assert proc.returncode == 3
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "infra_fault"
    assert doc["failure_class"] == "environment"
    assert doc["trusted_execution"] is False


def test_config_sha256_and_default_network_policy(tmp_path: Path):
    runner = _load_runner_module()
    job_schema = _load_json(JOB_SCHEMA_PATH)

    job_a = _load_json(EXAMPLES_DIR / "probe-job.json")
    job_b = copy.deepcopy(job_a)
    job_b["job_id"] = "job-probe-retry-2"
    job_b["request_id"] = "req-retry-2"
    job_b["timeout_secs"] = 60
    del job_b["resource_limits"]["network"]

    assert _validate_with_schema(job_b, job_schema) == []
    assert runner.validate_job(job_b) == []
    assert runner.compute_config_sha256(job_a) == runner.compute_config_sha256(job_b)

    job_c = copy.deepcopy(job_a)
    job_c["params"]["end_even"] = 1008
    assert runner.compute_config_sha256(job_a) != runner.compute_config_sha256(job_c)

    job_b_path = tmp_path / "default-net-job.json"
    job_b_path.write_text(json.dumps(job_b), encoding="utf-8")
    out_path = tmp_path / "default-net-result.json"
    proc = _run_cli("--job", str(job_b_path), "--out", str(out_path))
    assert proc.returncode == 0, proc.stderr


def test_forged_offline_lean4_passed_and_digest_tamper_rejected(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    forged = _load_json(EXAMPLES_DIR / "lean4-result.json")
    forged["ok"] = True
    forged["verdict"] = "passed"
    forged["failure_class"] = None
    forged["trusted_execution"] = False
    forged["result_sha256"] = runner.compute_result_sha256(forged)

    assert _validate_with_schema(forged, result_schema) != []
    assert runner.validate_result(forged, verify_digest=True) != []

    forged_path = tmp_path / "forged-lean4-passed.json"
    forged_path.write_text(json.dumps(forged), encoding="utf-8")
    proc = _run_cli("--validate-result", str(forged_path))
    assert proc.returncode == 2
    assert "trusted_execution" in proc.stderr

    # Tampering result_sha256 on an otherwise schema-valid result must fail --validate-result.
    tampered = _load_json(EXAMPLES_DIR / "probe-result.json")
    first = "0" if tampered["result_sha256"][0] != "0" else "1"
    tampered["result_sha256"] = first + tampered["result_sha256"][1:]
    tampered_path = tmp_path / "tampered-digest.json"
    tampered_path.write_text(json.dumps(tampered), encoding="utf-8")
    assert runner.validate_result(tampered, verify_digest=True) != []
    proc_tamper = _run_cli("--validate-result", str(tampered_path))
    assert proc_tamper.returncode == 2
    assert "result_sha256 mismatch" in proc_tamper.stderr


def test_unknown_top_level_and_nested_keys_rejected():
    runner = _load_runner_module()
    job_schema = _load_json(JOB_SCHEMA_PATH)
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    bad_job = _load_json(EXAMPLES_DIR / "probe-job.json")
    bad_job["unexpected_field"] = 123
    assert _validate_with_schema(bad_job, job_schema) != []
    assert runner.validate_job(bad_job) != []

    bad_limits = _load_json(EXAMPLES_DIR / "probe-job.json")
    bad_limits["resource_limits"]["gpu_count"] = 1
    assert _validate_with_schema(bad_limits, job_schema) != []
    assert runner.validate_job(bad_limits) != []

    bad_result = _load_json(EXAMPLES_DIR / "probe-result.json")
    bad_result["extra_key"] = True
    assert _validate_with_schema(bad_result, result_schema) != []
    assert runner.validate_result(bad_result, verify_digest=False) != []

    bad_artifact = _load_json(EXAMPLES_DIR / "probe-result.json")
    bad_artifact["artifacts"][0]["path"] = "/tmp/x"
    assert _validate_with_schema(bad_artifact, result_schema) != []
    assert runner.validate_result(bad_artifact, verify_digest=False) != []


@pytest.mark.parametrize(
    "bad_name",
    [
        "../escape.json",
        "sub/../escape.json",
        "/etc/passwd",
        r"C:\Windows\win.ini",
        "C:/abs.json",
        r"dir\file.json",
        "./local.json",
        "dir/./file.json",
        "dir//file.json",
        "dir/",
        ".hidden",
        "foo..bar.json",
        "trailing.",
        "safe.json\n",
        "",
    ],
)
def test_artifact_path_traversal_and_unsafe_names_rejected(bad_name: str):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    res = _load_json(EXAMPLES_DIR / "probe-result.json")
    res["artifacts"][0]["name"] = bad_name
    # Python's jsonschema uses re.search where '$' matches before trailing '\n',
    # whereas ECMA-262 '$' and reference_runner.py reject trailing '\n'.
    assert (
        _validate_with_schema(
            res,
            result_schema,
            check_jsonschema_parity=not bad_name.endswith("\n"),
        )
        != []
    )
    assert runner.validate_result(res, verify_digest=False) != []


@pytest.mark.parametrize(
    "ok, verdict, failure_class, trusted",
    [
        (False, "passed", None, True),
        (True, "passed", "proof_rejected", True),
        (True, "passed", None, False),
        (True, "not_run", None, False),
        (False, "not_run", "environment", False),
        (False, "not_run", None, True),
        (True, "failed", "proof_rejected", True),
        (False, "failed", None, True),
        (False, "failed", "timeout", True),
        (False, "failed", "proof_rejected", False),
        (True, "infra_fault", "timeout", False),
        (False, "infra_fault", None, False),
        (False, "infra_fault", "proof_rejected", False),
    ],
)
def test_invalid_verdict_and_failure_class_combinations_rejected(
    ok: bool,
    verdict: str,
    failure_class: str | None,
    trusted: bool,
):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    res = _load_json(EXAMPLES_DIR / "probe-result.json")
    res["ok"] = ok
    res["verdict"] = verdict
    res["failure_class"] = failure_class
    res["trusted_execution"] = trusted

    assert _validate_with_schema(res, result_schema) != []
    assert runner.validate_result(res, verify_digest=False) != []


def test_source_provenance_dependent_required_and_metric_types():
    runner = _load_runner_module()
    job_schema = _load_json(JOB_SCHEMA_PATH)
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    job_half = _load_json(EXAMPLES_DIR / "lean4-job.json")
    del job_half["source_version"]
    assert _validate_with_schema(job_half, job_schema) != []
    assert runner.validate_job(job_half) != []

    res_half = _load_json(EXAMPLES_DIR / "lean4-result.json")
    del res_half["source_delivery_id"]
    assert _validate_with_schema(res_half, result_schema) != []
    assert runner.validate_result(res_half, verify_digest=False) != []

    for bad_metrics in (
        {"duration_ms": -1},
        {"duration_ms": True},
        {"duration_ms": 0, "bad_str": "12"},
        {"duration_ms": 0, "bad_bool": False},
    ):
        res_bad = _load_json(EXAMPLES_DIR / "probe-result.json")
        res_bad["metrics"] = bad_metrics
        assert _validate_with_schema(res_bad, result_schema) != []
        assert runner.validate_result(res_bad, verify_digest=False) != []


def test_invalid_job_inputs_return_exit_2_and_structured_result(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    # 1. Malformed JSON syntax
    bad_syntax = tmp_path / "bad-syntax.json"
    bad_syntax.write_text("{not valid json", encoding="utf-8")

    # 2. Schema violation (unknown top-level key)
    bad_schema_doc = _load_json(EXAMPLES_DIR / "probe-job.json")
    bad_schema_doc["extra"] = "nope"
    bad_schema = tmp_path / "bad-schema.json"
    bad_schema.write_text(json.dumps(bad_schema_doc), encoding="utf-8")

    # 3. Runner param violation (odd start_even)
    bad_probe_doc = _load_json(EXAMPLES_DIR / "probe-job.json")
    bad_probe_doc["params"]["start_even"] = 5
    bad_probe = tmp_path / "bad-probe-params.json"
    bad_probe.write_text(json.dumps(bad_probe_doc), encoding="utf-8")

    # 4. Lean entrypoint path traversal
    bad_lean_doc = _load_json(EXAMPLES_DIR / "lean4-job.json")
    bad_lean_doc["params"]["entrypoint"] = "../escape.lean"
    bad_lean = tmp_path / "bad-lean-entrypoint.json"
    bad_lean.write_text(json.dumps(bad_lean_doc), encoding="utf-8")

    # 5. Missing file
    missing_file = tmp_path / "does-not-exist.json"

    for idx, job_file in enumerate((bad_syntax, bad_schema, bad_probe, bad_lean, missing_file)):
        out_path = tmp_path / f"invalid-out-{idx}.json"
        proc = _run_cli("--job", str(job_file), "--out", str(out_path))
        assert proc.returncode == 2, f"{job_file.name}: rc={proc.returncode} stderr={proc.stderr}"
        doc = _load_json(out_path)
        assert _validate_with_schema(doc, result_schema) == []
        assert runner.validate_result(doc, verify_digest=True) == []
        assert doc["ok"] is False
        assert doc["verdict"] == "infra_fault"
        assert doc["failure_class"] == "invalid_input"
        assert doc["trusted_execution"] is False


def test_timeout_returns_exit_124_and_structured_timeout_result(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    job = _load_json(EXAMPLES_DIR / "probe-job.json")
    job["job_id"] = "job-probe-timeout"
    job["timeout_secs"] = 1
    job["params"] = {"mode": "delay_probe", "delay_ms": 5000}

    job_path = tmp_path / "timeout-job.json"
    job_path.write_text(json.dumps(job), encoding="utf-8")
    out_path = tmp_path / "timeout-result.json"

    proc = _run_cli("--job", str(job_path), "--out", str(out_path), timeout=15.0)
    assert proc.returncode == 124
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "infra_fault"
    assert doc["failure_class"] == "timeout"
    assert doc["trusted_execution"] is False
    assert doc["metrics"]["duration_ms"] >= 900


def test_resource_limit_max_output_bytes_returns_exit_3(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    job = _load_json(EXAMPLES_DIR / "probe-job.json")
    job["job_id"] = "job-probe-output-cap"
    job["resource_limits"]["max_output_bytes"] = 1024
    job["params"] = {
        "mode": "even_goldbach_range",
        "start_even": 1000,
        "end_even": 1100,
        "step": 2,
        "require_min_representations": 1,
    }
    job_path = tmp_path / "cap-job.json"
    job_path.write_text(json.dumps(job), encoding="utf-8")
    out_path = tmp_path / "cap-result.json"
    art_dir = tmp_path / "cap-artifacts"

    proc = _run_cli(
        "--job", str(job_path), "--out", str(out_path), "--artifacts-dir", str(art_dir)
    )
    assert proc.returncode == 3
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "infra_fault"
    assert doc["failure_class"] == "resource_limit"
    assert doc["trusted_execution"] is False
    assert doc["artifacts"] == []
    if art_dir.exists():
        assert list(art_dir.iterdir()) == []


def test_combined_output_limit_prevents_artifact_write_or_clobber(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    # probe-report.json for [1000, 1006] is 850 bytes (<= 1200 alone),
    # while combined artifact + result.json (~2200 bytes) exceeds 1200.
    job = _load_json(EXAMPLES_DIR / "probe-job.json")
    job["job_id"] = "job-probe-combined-cap"
    job["resource_limits"]["max_output_bytes"] = 1200
    job_path = tmp_path / "combined-cap-job.json"
    job_path.write_text(json.dumps(job), encoding="utf-8")

    # Case 1: non-existent artifacts_dir must not be created at all.
    out_fresh = tmp_path / "combined-fresh-result.json"
    fresh_art_dir = tmp_path / "fresh-artifacts"
    proc_fresh = _run_cli(
        "--job", str(job_path), "--out", str(out_fresh), "--artifacts-dir", str(fresh_art_dir)
    )
    assert proc_fresh.returncode == 3
    doc_fresh = _load_json(out_fresh)
    assert _validate_with_schema(doc_fresh, result_schema) == []
    assert runner.validate_result(doc_fresh, verify_digest=True) == []
    assert doc_fresh["ok"] is False
    assert doc_fresh["verdict"] == "infra_fault"
    assert doc_fresh["failure_class"] == "resource_limit"
    assert doc_fresh["artifacts"] == []
    assert not fresh_art_dir.exists()

    # Case 2: pre-existing artifact file must NOT be clobbered or unlinked.
    existing_art_dir = tmp_path / "existing-artifacts"
    existing_art_dir.mkdir()
    sentinel = existing_art_dir / "probe-report.json"
    sentinel.write_bytes(b"ORIGINAL_SENTINEL\n")
    out_existing = tmp_path / "combined-existing-result.json"
    proc_existing = _run_cli(
        "--job",
        str(job_path),
        "--out",
        str(out_existing),
        "--artifacts-dir",
        str(existing_art_dir),
    )
    assert proc_existing.returncode == 3
    doc_existing = _load_json(out_existing)
    assert doc_existing["verdict"] == "infra_fault"
    assert doc_existing["failure_class"] == "resource_limit"
    assert sentinel.read_bytes() == b"ORIGINAL_SENTINEL\n"


def test_lone_surrogate_json_returns_exit_2_invalid_input(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    job_text = (
        '{"schema_version":1,"job_id":"job-surrogate","runner_kind":"lab_probe",'
        '"timeout_secs":10,"resource_limits":{"max_memory_mb":256,"max_cpus":1,'
        '"max_output_bytes":65536,"network":"none"},'
        '"params":{"mode":"even_goldbach_range","start_even":1000,"end_even":1002,'
        '"note":"\\ud800"}}'
    )
    job_path = tmp_path / "surrogate-job.json"
    job_path.write_text(job_text, encoding="utf-8")
    out_path = tmp_path / "surrogate-result.json"

    proc = _run_cli("--job", str(job_path), "--out", str(out_path))
    assert proc.returncode == 2, proc.stderr
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "infra_fault"
    assert doc["failure_class"] == "invalid_input"
    assert doc["trusted_execution"] is False

    # --validate-job and --validate-result must also exit 2 instead of crashing.
    proc_vj = _run_cli("--validate-job", str(job_path))
    assert proc_vj.returncode == 2

    res_text = json.dumps(_load_json(EXAMPLES_DIR / "probe-result.json")).replace(
        "execution-only", "bad-\\ud800-diag"
    )
    bad_res_path = tmp_path / "surrogate-bad-result.json"
    bad_res_path.write_text(res_text, encoding="utf-8")
    proc_vr = _run_cli("--validate-result", str(bad_res_path))
    assert proc_vr.returncode == 2

    # In-process validator rejects lone surrogates too.
    in_mem_job = _load_json(EXAMPLES_DIR / "probe-job.json")
    in_mem_job["params"]["bad"] = "\ud800"
    assert runner.validate_job(in_mem_job) != []


def test_deeply_nested_json_returns_exit_2_invalid_input(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    deep_raw = "[" * 5000 + "]" * 5000
    deep_path = tmp_path / "deep-5000.json"
    deep_path.write_text(deep_raw, encoding="utf-8")
    out_path = tmp_path / "deep-5000-result.json"

    proc = _run_cli("--job", str(deep_path), "--out", str(out_path))
    assert proc.returncode == 2, proc.stderr
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["ok"] is False
    assert doc["verdict"] == "infra_fault"
    assert doc["failure_class"] == "invalid_input"
    assert doc["trusted_execution"] is False

    assert _run_cli("--validate-job", str(deep_path)).returncode == 2
    assert _run_cli("--validate-result", str(deep_path)).returncode == 2


def test_oversized_files_bounded_read_returns_exit_2(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    oversized = tmp_path / "oversized.json"
    oversized.write_bytes(b" " * (runner.MAX_JOB_FILE_BYTES + 32))
    out_path = tmp_path / "oversized-result.json"

    proc = _run_cli("--job", str(oversized), "--out", str(out_path))
    assert proc.returncode == 2
    doc = _load_json(out_path)
    assert _validate_with_schema(doc, result_schema) == []
    assert runner.validate_result(doc, verify_digest=True) == []
    assert doc["verdict"] == "infra_fault"
    assert doc["failure_class"] == "invalid_input"

    assert _run_cli("--validate-job", str(oversized)).returncode == 2
    assert _run_cli("--validate-result", str(oversized)).returncode == 2


def test_symlink_in_artifacts_dir_returns_exit_3_environment(tmp_path: Path):
    runner = _load_runner_module()
    result_schema = _load_json(RESULT_SCHEMA_PATH)

    probe_target = tmp_path / "symlink-probe-target.txt"
    probe_target.write_bytes(b"DO_NOT_TOUCH\n")
    probe_link = tmp_path / "symlink-probe-link.txt"
    try:
        os.symlink(probe_target, probe_link)
    except (OSError, NotImplementedError):
        pytest.skip("OS does not permit symlink creation in this environment")
    probe_link.unlink()

    job_path = EXAMPLES_DIR / "probe-job.json"

    # Case 1: pre-existing file symlink inside artifacts_dir pointing outside.
    art_dir_file = tmp_path / "art-file-link"
    art_dir_file.mkdir()
    outside_secret = tmp_path / "outside-secret.json"
    outside_secret.write_bytes(b"DO_NOT_TOUCH\n")
    link_artifact = art_dir_file / "probe-report.json"
    os.symlink(outside_secret, link_artifact)

    out_1 = tmp_path / "symlink-res-1.json"
    proc_1 = _run_cli(
        "--job", str(job_path), "--out", str(out_1), "--artifacts-dir", str(art_dir_file)
    )
    assert proc_1.returncode == 3, proc_1.stderr
    doc_1 = _load_json(out_1)
    assert _validate_with_schema(doc_1, result_schema) == []
    assert runner.validate_result(doc_1, verify_digest=True) == []
    assert doc_1["ok"] is False
    assert doc_1["verdict"] == "infra_fault"
    assert doc_1["failure_class"] == "environment"
    assert doc_1["artifacts"] == []
    assert outside_secret.read_bytes() == b"DO_NOT_TOUCH\n"
    assert link_artifact.is_symlink()

    # Case 2: intra-dir symlink pointing to "." (must not write into parent dir).
    art_dir_dot = tmp_path / "art-dot-link"
    art_dir_dot.mkdir()
    os.symlink(".", art_dir_dot / "probe-report.json", target_is_directory=True)
    before_parent = {p.name for p in tmp_path.iterdir()}

    out_2 = tmp_path / "symlink-res-2.json"
    proc_2 = _run_cli(
        "--job", str(job_path), "--out", str(out_2), "--artifacts-dir", str(art_dir_dot)
    )
    assert proc_2.returncode == 3, proc_2.stderr
    doc_2 = _load_json(out_2)
    assert _validate_with_schema(doc_2, result_schema) == []
    assert doc_2["verdict"] == "infra_fault"
    assert doc_2["failure_class"] == "environment"
    after_parent = {p.name for p in tmp_path.iterdir()}
    assert after_parent - before_parent == {"symlink-res-2.json"}

    # Case 3: artifacts_dir itself is a symlink.
    real_dir = tmp_path / "real-art-dir"
    real_dir.mkdir()
    symlink_dir = tmp_path / "symlink-art-dir"
    os.symlink(real_dir, symlink_dir, target_is_directory=True)

    out_3 = tmp_path / "symlink-res-3.json"
    proc_3 = _run_cli(
        "--job", str(job_path), "--out", str(out_3), "--artifacts-dir", str(symlink_dir)
    )
    assert proc_3.returncode == 3, proc_3.stderr
    doc_3 = _load_json(out_3)
    assert _validate_with_schema(doc_3, result_schema) == []
    assert doc_3["verdict"] == "infra_fault"
    assert doc_3["failure_class"] == "environment"
    assert list(real_dir.iterdir()) == []

    # Case 4: intermediate directory symlink inside artifacts_dir (intra-dir).
    art_dir_nested = tmp_path / "art-nested-link"
    art_dir_nested.mkdir()
    real_sub = art_dir_nested / "real_sub"
    real_sub.mkdir()
    os.symlink(real_sub, art_dir_nested / "sub", target_is_directory=True)
    try:
        runner._write_artifacts(art_dir_nested, [("sub/report.json", b"{}\n", "application/json")])
    except RuntimeError as exc:
        assert "symlink" in str(exc)
    else:
        raise AssertionError("expected RuntimeError for intermediate directory symlink")
    assert list(real_sub.iterdir()) == []
