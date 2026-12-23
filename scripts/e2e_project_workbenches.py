"""Cross-repo end-to-end regression for #886 (P0-E) with two workbenches and an offline Verifier.

Runs real, independent OS processes with zero compile-time dependency from
ProofMesh on either workbench repository and zero database credentials passed
to either workbench process:

1. Verifies pinned commits and byte-exact bench.json manifests against
   ``tests/cross_repo/workbenches-v1.json`` and ProofMesh fixtures.
2. Migrates an empty PostgreSQL 16 database and starts standalone ``pm-host``
   with ``PROOFMESH_CAPABILITIES=health,runtime,projects``.
3. Binds ``parity-725`` and ``lean4-proof`` into projects ``alpha`` and ``beta``.
4. Runs ``ProofMesh-Bench-725`` (``pm-parity-lab``) as an isolated process,
   checks deterministic excerpt & SHA-256 digests, submits with 24-way
   concurrent replay (concurrency=8), tests ``409 request_id_conflict``,
   ``403 self_review_forbidden``, and non-author acceptance.
5. Creates referenced Lean work with 24-way concurrent replay, verifies
   ``OPEN / unverified / numerical``, verifies cross-project ``beta`` 404
   isolation, and pauses ``parity-725``.
6. Runs ``ProofMesh-Bench-Lean4`` (``expand_skeleton`` + ``assemblable_set``)
   as an isolated process after verifying the fetched source report SHA-256,
   claims the Lean work as ``Ada``, and submits the ``decomposition`` planning
   draft with 24-way concurrent replay, verifying ``SUBMITTED / pending / unverified``.
7. Restarts ``pm-host`` without ``projects`` (verifying local ``404``),
   restarts with ``projects`` (verifying state and receipt replay), pauses and
   resumes Lean with 725 active, and runs explicit 1-byte tamper negative checks.
8. Exercises offline queue receipts if a pinned Verifier checkout is supplied.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any
from urllib.error import HTTPError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_PIN_FILE = ROOT / "tests/cross_repo/workbenches-v1.json"


class CrossRepoMismatchError(RuntimeError):
    """Raised when a pinned input, manifest, excerpt, or state invariant diverges."""

    def __init__(self, step: str, detail: str) -> None:
        self.step = step
        self.detail = detail
        super().__init__(f"[{step}] {detail}")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_pin(pin_path: Path = DEFAULT_PIN_FILE) -> dict[str, Any]:
    return json.loads(pin_path.read_text(encoding="utf-8"))


def verify_manifest_bytes(
    *,
    bench_key: str,
    actual_bytes: bytes,
    expected_fixture_bytes: bytes,
    expected_sha256: str,
    expected_bench_id: str,
    expected_version: str,
) -> dict[str, Any]:
    step = f"manifest/{bench_key}"
    actual_sha = sha256_bytes(actual_bytes)
    if actual_sha != expected_sha256:
        raise CrossRepoMismatchError(
            step,
            f"manifest sha256 mismatch: expected {expected_sha256}, got {actual_sha}",
        )
    if actual_bytes != expected_fixture_bytes:
        raise CrossRepoMismatchError(
            step,
            "bench.json bytes diverge from pinned ProofMesh fixture",
        )
    manifest = json.loads(actual_bytes.decode("utf-8"))
    if manifest.get("schema_version") != 1:
        raise CrossRepoMismatchError(step, f"unexpected schema_version: {manifest.get('schema_version')!r}")
    if manifest.get("bench_id") != expected_bench_id:
        raise CrossRepoMismatchError(step, f"unexpected bench_id: {manifest.get('bench_id')!r}")
    if manifest.get("version") != expected_version:
        raise CrossRepoMismatchError(step, f"unexpected version: {manifest.get('version')!r}")
    for kind, meta in manifest.get("delivery_kinds", {}).items():
        if meta.get("auto_accept_on_verify_pass", False) is not False:
            raise CrossRepoMismatchError(
                step,
                f"delivery kind {kind!r} must keep auto_accept_on_verify_pass false/omitted",
            )
    return manifest


def format_725_excerpt(raw_report: dict[str, Any], excerpt_keys: list[str]) -> bytes:
    excerpt: dict[str, Any] = {}
    for key in excerpt_keys:
        if key == "samples":
            rows = raw_report.get("rows")
            if isinstance(rows, list):
                excerpt["samples"] = [row["N"] for row in rows]
            else:
                excerpt["samples"] = raw_report["samples"]
        else:
            excerpt[key] = raw_report[key]
    return (json.dumps(excerpt, sort_keys=True, indent=2, ensure_ascii=False) + "\n").encode("utf-8")


def verify_report_excerpt(
    *,
    actual_bytes: bytes,
    expected_fixture_bytes: bytes,
    expected: dict[str, Any],
) -> dict[str, Any]:
    step = "report/parity-725"
    actual_sha = sha256_bytes(actual_bytes)
    if actual_sha != expected["content_sha256"]:
        raise CrossRepoMismatchError(
            step,
            f"excerpt content_sha256 mismatch: expected {expected['content_sha256']}, got {actual_sha}",
        )
    if actual_bytes != expected_fixture_bytes:
        raise CrossRepoMismatchError(
            step,
            "generated excerpt bytes diverge from pinned bench-725-report.json",
        )
    parsed = json.loads(actual_bytes.decode("utf-8"))
    for field in ("config_sha256", "report_sha256", "samples", "rough_control_verdict", "proof_status"):
        if parsed.get(field) != expected[field]:
            raise CrossRepoMismatchError(
                step,
                f"field {field!r} mismatch: expected {expected[field]!r}, got {parsed.get(field)!r}",
            )
    return parsed


def run_tamper_negative_checks(
    pin: dict[str, Any],
    manifest_725_bytes: bytes,
    report_725_bytes: bytes,
) -> dict[str, str]:
    """Prove 1-byte tampering of a manifest or report excerpt fails with step context."""
    b725 = pin["bench_725"]
    fixture_manifest = (ROOT / b725["pm_manifest_fixture"]).read_bytes()
    fixture_report = (ROOT / b725["pm_report_fixture"]).read_bytes()

    tampered_manifest = bytearray(manifest_725_bytes)
    tampered_manifest[0] ^= 0x20
    try:
        verify_manifest_bytes(
            bench_key="parity-725",
            actual_bytes=bytes(tampered_manifest),
            expected_fixture_bytes=fixture_manifest,
            expected_sha256=b725["manifest_sha256"],
            expected_bench_id=b725["bench_id"],
            expected_version=b725["manifest_version"],
        )
    except CrossRepoMismatchError as exc:
        if exc.step != "manifest/parity-725":
            raise AssertionError(f"unexpected tamper step: {exc.step}") from exc
        manifest_step = exc.step
    else:
        raise AssertionError("1-byte manifest tamper unexpectedly passed verification")

    tampered_report = bytearray(report_725_bytes)
    tampered_report[-2] ^= 0x01
    try:
        verify_report_excerpt(
            actual_bytes=bytes(tampered_report),
            expected_fixture_bytes=fixture_report,
            expected=b725["expected"],
        )
    except CrossRepoMismatchError as exc:
        if exc.step != "report/parity-725":
            raise AssertionError(f"unexpected tamper step: {exc.step}") from exc
        report_step = exc.step
    else:
        raise AssertionError("1-byte report tamper unexpectedly passed verification")

    return {
        "manifest_1byte_tamper_detected_step": manifest_step,
        "report_1byte_tamper_detected_step": report_step,
    }


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def docker_postgres(stack: ExitStack) -> str:
    container = subprocess.check_output(
        [
            "docker",
            "run",
            "--rm",
            "-d",
            "-p",
            "127.0.0.1::5432",
            "-e",
            "POSTGRES_HOST_AUTH_METHOD=trust",
            "postgres:16-alpine",
        ],
        text=True,
    ).strip()
    stack.callback(
        subprocess.run,
        ["docker", "stop", "-t", "2", container],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    for _ in range(60):
        probe = subprocess.run(
            ["docker", "exec", container, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if probe.returncode == 0:
            host_port = subprocess.check_output(
                ["docker", "port", container, "5432/tcp"], text=True
            ).strip().splitlines()[0]
            return f"postgresql://postgres@{host_port}/postgres"
        time.sleep(1)
    raise RuntimeError("PostgreSQL 16 container did not become ready in time")


def start_pm_host(
    *,
    host_bin: Path,
    dsn: str,
    routes: str,
    secret: str,
    schema: str | None = None,
    verifier_env: dict[str, str] | None = None,
) -> tuple[subprocess.Popen[str], str]:
    port = free_port()
    env = {
        **{k: os.environ[k] for k in ("PATH", "SYSTEMROOT") if k in os.environ},
        "PROOFMESH_DATABASE_URL": dsn,
        "PROOFMESH_RUST_BIND": f"127.0.0.1:{port}",
        "PROOFMESH_CAPABILITIES": routes,
        "PROOFMESH_RUST_BACKGROUND_TASKS": "0",
        "PROOFMESH_RUST_BACKEND": "mock",
        "PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS": "true",
        "PROOFMESH_RUST_HOST_TOKEN": f"Host-{secret}",
        "PROOFMESH_RUST_MEMBER_TOKENS": (
            f"Plan:Plan-{secret}:planner;"
            f"Author:Author-{secret}:planner;"
            f"Ada:Ada-{secret}:prover;"
            f"Worker:Worker-{secret}:verifier;"
            f"Admin:Admin-{secret}:admin"
        ),
        "RUST_LOG": "warn",
    }
    if verifier_env:
        if any(not k.startswith("PM_VERIFY_") for k in verifier_env):
            raise ValueError("only verifier settings can be extended")
        env.update(verifier_env, PROOFMESH_RUST_BACKGROUND_TASKS="1", PROOFMESH_RUST_BACKEND="lean")
    if schema:
        env["PROOFMESH_RUST_PG_SCHEMA"] = schema
    # No pipe reader runs during the outage drills. An unread pipe can
    # block the reconciler itself before the independent queue comes back.
    with tempfile.TemporaryFile() as log:
        proc = subprocess.Popen(
            [str(host_bin)],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            text=True,
        )
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                log.seek(0)
                diagnostic = log.read(4096).decode("utf-8", errors="replace")
                raise RuntimeError(f"pm-host exited early ({proc.returncode}): {diagnostic}")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                    return proc, f"http://127.0.0.1:{port}/api/v4/projects"
            except OSError:
                time.sleep(0.05)
    proc.kill()
    proc.wait()
    raise RuntimeError("pm-host did not bind within 20s")


def stop_proc(proc: subprocess.Popen[str]) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def http_call(
    base_url: str,
    secret: str,
    actor: str,
    method: str,
    path: str,
    body: dict[str, Any] | None = None,
    expected_status: int = 200,
) -> dict[str, Any]:
    headers: dict[str, str] = {}
    if actor:
        headers["Authorization"] = f"Bearer {actor}-{secret}"
    data: bytes | None = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
    req = Request(f"{base_url}{path}", data=data, headers=headers, method=method)
    try:
        with urlopen(req, timeout=15) as resp:
            status = resp.status
            cache_control = resp.headers.get("Cache-Control", "")
            raw = resp.read().decode("utf-8")
    except HTTPError as err:
        status = err.code
        cache_control = err.headers.get("Cache-Control", "")
        raw = err.read().decode("utf-8")
    if status != expected_status:
        raise CrossRepoMismatchError(
            f"http/{method} {path}",
            f"actor={actor} expected HTTP {expected_status}, got {status}: {raw}",
        )
    if 200 <= status < 300 and cache_control.lower() != "no-store":
        raise CrossRepoMismatchError(
            f"http/{method} {path}",
            f"expected Cache-Control: no-store, got {cache_control!r}",
        )
    return json.loads(raw)


def concurrent_post(
    base_url: str,
    secret: str,
    actor: str,
    path: str,
    body: dict[str, Any],
    total: int,
    workers: int,
) -> dict[str, Any]:
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [
            pool.submit(http_call, base_url, secret, actor, "POST", path, body, 200)
            for _ in range(total)
        ]
        results = [f.result() for f in futures]
    first = results[0]
    for idx, item in enumerate(results[1:], start=1):
        if item != first:
            raise CrossRepoMismatchError(
                f"concurrency/{path}",
                f"replay #{idx} diverged from first receipt: {item!r} != {first!r}",
            )
    return first


def bench_env() -> dict[str, str]:
    """Keep the toolchain environment separate from the Host and test database."""
    return {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("PROOFMESH_", "PG")) and k not in {"DATABASE_URL", "PM_SHADOW_TOKEN"}
    }


def check_events(work: dict[str, Any], expected: list[str]) -> None:
    actual = [event["event_kind"] for event in work["events"]]
    if actual != expected:
        raise CrossRepoMismatchError("events/" + work["work_id"], f"{actual} != {expected}")


def run_bench_725_process(bench_725: Path, pin: dict[str, Any]) -> bytes:
    b725 = pin["bench_725"]
    manifest_toml = bench_725 / "rust/Cargo.toml"
    fixture = bench_725 / b725["fixture"]
    # Scrub PM database credentials and member secrets from the workbench environment.
    env = bench_env()
    cmd = [
        "cargo",
        "run",
        "-q",
        "--locked",
        "--manifest-path",
        str(manifest_toml),
        "-p",
        "pm-parity-lab",
        "--",
        "run",
        str(fixture),
        *b725["args"],
    ]
    out = subprocess.check_output(cmd, env=env, text=True)
    raw_report = json.loads(out)
    return format_725_excerpt(raw_report, b725["excerpt_keys"])


def run_bench_725_delivery_recovery_tests(bench_725: Path) -> None:
    manifest_toml = bench_725 / "rust/Cargo.toml"
    env = bench_env()
    subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--manifest-path",
            str(manifest_toml),
            "-p",
            "pm-parity-daemon",
            "--test",
            "delivery_recovery",
        ],
        env=env,
        check=True,
    )


LEAN4_DRIVER_MAIN = r'''
use bench_lean4::planning::{
    build_decomposition_draft, build_leaf_draft, check_draft_replay, check_receipt_work_version,
    verify_source, DecompositionDraftInput, LeafDraftInput, ReplayOutcome, SourceDelivery,
    SourceRef,
};
use std::env;
use std::fs;

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn req_env(key: &str) -> String {
    env::var(key).unwrap_or_else(|_| panic!("missing env {key}"))
}

fn main() {
    let prefix = req_env("LEAN4_SKELETON_PREFIX");
    let skeleton_source = fs::read_to_string(req_env("LEAN4_SKELETON_FILE"))
        .expect("read skeleton file");
    let source_content = fs::read_to_string(req_env("LEAN4_SOURCE_CONTENT_FILE"))
        .expect("read source content file");
    let delivery_id = req_env("LEAN4_SOURCE_DELIVERY_ID");
    let expected_sha = req_env("LEAN4_SOURCE_SHA256");

    let source_delivery = SourceDelivery {
        project_id: "alpha".into(),
        work_id: "probe".into(),
        delivery_id: delivery_id.clone(),
        version: 1,
        review_status: req_env("LEAN4_SOURCE_REVIEW_STATUS"),
        verification_status: req_env("LEAN4_SOURCE_VERIFICATION_STATUS"),
        evidence_level: req_env("LEAN4_SOURCE_EVIDENCE_LEVEL"),
        content: source_content,
        content_sha256: expected_sha.clone(),
    };
    let expected_ref = SourceRef {
        project_id: "alpha".into(),
        delivery_id,
        version: 1,
        expected_content_sha256: expected_sha,
    };

    let verified = verify_source(&source_delivery, &expected_ref)
        .expect("verify_source failed on accepted live delivery");
    assert_eq!(verified.evidence_level, "numerical");

    // 1-byte tamper negative check inside Bench-Lean4 source verification.
    let mut tampered = source_delivery.clone();
    tampered.content.push(' ');
    assert!(
        verify_source(&tampered, &expected_ref).is_err(),
        "tampered source content must fail verify_source"
    );

    let draft = build_decomposition_draft(&DecompositionDraftInput {
        project_id: "alpha".into(),
        work_id: "theorem".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "p0e-lean4-draft-1".into(),
        prefix,
        difficulty: "chore".into(),
        imports: vec!["Init".into()],
        skeleton_source,
        source: Some(verified.clone()),
    })
    .expect("build_decomposition_draft failed");
    assert_eq!(draft.kind, "decomposition");
    assert_eq!(draft.evidence_level, "planning_draft");
    assert_eq!(draft.verification_status, "unverified");
    assert!(draft.content.ends_with('\n'));
    assert_eq!(
        check_draft_replay(&draft, &draft).expect("replay check"),
        ReplayOutcome::IdenticalReplay
    );

    check_receipt_work_version(1, 1).expect("matching work_version passes");
    assert!(
        check_receipt_work_version(1, 2).is_err(),
        "stale work_version must be rejected"
    );

    let leaf = build_leaf_draft(&LeafDraftInput {
        project_id: "alpha".into(),
        work_id: "theorem".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "p0e-lean4-leaf-1".into(),
        frozen_statement: "theorem sample_gap_1 : (1000 : Nat) % 2 = 0".into(),
        imports: vec!["Init".into()],
        proof_body: "by decide".into(),
        source: Some(verified),
    })
    .expect("build_leaf_draft failed");
    assert_eq!(leaf.kind, "leaf_proof");
    assert_eq!(leaf.evidence_level, "candidate_proof");
    assert_eq!(leaf.verification_status, "unverified");

    let children_json: Vec<String> = draft
        .children
        .iter()
        .map(|c| {
            format!(
                "{{\"hole_name\":{},\"node_id\":{},\"statement\":{}}}",
                esc(c.hole_name.as_deref().unwrap_or("")),
                esc(&c.node_id),
                esc(&c.statement)
            )
        })
        .collect();
    println!(
        "{{\"children\":[{}],\"config_sha256\":{},\"content\":{},\"content_sha256\":{},\"evidence_level\":{},\"input_fingerprint\":{},\"leaf_content\":{},\"leaf_draft_sha256\":{},\"verification_status\":{}}}",
        children_json.join(","),
        esc(&draft.config_sha256),
        esc(&draft.content),
        esc(&draft.content_sha256),
        esc(draft.evidence_level),
        esc(&draft.input_fingerprint),
        esc(&leaf.content),
        esc(&leaf.content_sha256),
        esc(draft.verification_status),
    );
}
'''


def run_bench_lean4_process(
    bench_lean4: Path,
    pin: dict[str, Any],
    fetched_source: dict[str, Any],
    source_delivery_id: str,
) -> dict[str, Any]:
    lean_cfg = pin["bench_lean4"]
    env = bench_env()
    with tempfile.TemporaryDirectory(prefix="pm-lean4-driver-") as tmpdir:
        drv = Path(tmpdir)
        (drv / "src").mkdir()
        lean_path = bench_lean4.resolve().as_posix()
        (drv / "Cargo.toml").write_text(
            (
                "[package]\n"
                'name = "lean4-p0e-driver"\n'
                'version = "0.1.0"\n'
                'edition = "2021"\n\n'
                "[dependencies]\n"
                f'bench-lean4 = {{ path = "{lean_path}" }}\n'
            ),
            encoding="utf-8",
        )
        (drv / "src/main.rs").write_text(LEAN4_DRIVER_MAIN, encoding="utf-8")
        skeleton_file = drv / "skeleton.lean"
        skeleton_file.write_bytes(lean_cfg["skeleton_source"].encode("utf-8"))
        source_file = drv / "source.json"
        source_file.write_bytes(fetched_source["content"].encode("utf-8"))
        env.update(
            {
                "LEAN4_SKELETON_PREFIX": lean_cfg["skeleton_prefix"],
                "LEAN4_SKELETON_FILE": str(skeleton_file),
                "LEAN4_SOURCE_CONTENT_FILE": str(source_file),
                "LEAN4_SOURCE_DELIVERY_ID": source_delivery_id,
                "LEAN4_SOURCE_SHA256": fetched_source["content_sha256"],
                "LEAN4_SOURCE_REVIEW_STATUS": fetched_source["review_status"],
                "LEAN4_SOURCE_VERIFICATION_STATUS": fetched_source["verification_status"],
                "LEAN4_SOURCE_EVIDENCE_LEVEL": fetched_source["evidence_level"],
            }
        )
        out = subprocess.check_output(
            [
                "cargo",
                "run",
                "-q",
                "--offline",
                "--manifest-path",
                str(drv / "Cargo.toml"),
            ],
            env=env,
            text=True,
        )
    return json.loads(out)


def build_contract_bin(manifest: Path, name: str) -> Path:
    build = subprocess.check_output(
        [
            "cargo", "build", "-q", "--message-format=json-render-diagnostics",
            "--locked", "--manifest-path", str(manifest), "--bin", name,
        ],
        env=bench_env(),
        text=True,
    )
    # A shared Cargo target directory can leave an older binary in target/debug.
    artifacts = [
        msg["executable"]
        for msg in map(json.loads, build.splitlines())
        if msg.get("reason") == "compiler-artifact" and msg.get("executable")
        and msg["target"]["name"] == name
    ]
    if len(artifacts) != 1 or not Path(artifacts[0]).is_file():
        raise FileNotFoundError(f"cargo did not report one {name} executable")
    return Path(artifacts[0]).resolve()


def run_verifier_offline_checks(
    verifier_dir: Path,
    pin: dict[str, Any],
    live_envelopes: list[dict[str, Any]],
    base: str,
    secret: str,
) -> dict[str, Any]:
    env = bench_env()
    bin_path = build_contract_bin(verifier_dir / "Cargo.toml", "pm-verifier-contract")
    bridge = build_contract_bin(ROOT / "rust/Cargo.toml", "verifier-shadow")
    vcfg = pin["verifier"]
    for key in ("example_725", "example_lean4"):
        raw = (verifier_dir / vcfg[key]).read_text(encoding="utf-8")
        out = subprocess.check_output([str(bin_path)], input=raw, env=env, text=True)
        parsed = json.loads(out)
        if parsed.get("execution") != "not_run" or parsed.get("verdict") is not None:
            raise CrossRepoMismatchError(
                f"verifier/preview/{key}",
                f"offline preview returned unexpected payload: {parsed!r}",
            )

    settled_requests: list[str] = []
    with tempfile.TemporaryDirectory(prefix="pm-verifier-e2e-") as tmpdir:
        state_dir = Path(tmpdir)
        clock = 100
        for envelope in live_envelopes:
            label = envelope["request_id"]
            cap = envelope["capability"]
            scope = state_dir / "scope.json"
            scope.write_text(json.dumps({
                "host": base.removesuffix("/api/v4/projects"),
                "project_id": envelope["project_id"],
                "bench_id": envelope["bench_id"],
                "capability": cap,
                "environment_id": envelope["environment_id"],
                "verifier": str(bin_path),
                "state_dir": str(state_dir.resolve()),
            }), encoding="utf-8")

            def shadow(op: str) -> dict[str, Any]:
                return json.loads(subprocess.check_output(
                    [str(bridge), op, str(scope), envelope["delivery_id"]],
                    env=dict(env, PM_SHADOW_TOKEN=f"Ada-{secret}"),
                    text=True, timeout=40,
                ))

            enq = shadow("enqueue")
            req_id = enq["request_id"]
            envelope = dict(envelope, request_id=req_id)
            assert enq["status"] == "enqueued" and enq["verification_status"] == "unverified"
            assert shadow("enqueue") == dict(enq, status="replayed")
            assert shadow("status")["state"] == "queued"

            def queue(op: str, *args: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
                return json.loads(subprocess.check_output(
                    [str(bin_path), op, "--state-dir", str(state_dir), "--now", str(clock), *args],
                    input=json.dumps(payload) if payload is not None else None,
                    env=env, text=True, timeout=15,
                ))

            # Same request identity cannot be rebound to another content digest.
            conflict = subprocess.run(
                [str(bin_path), "enqueue", "--state-dir", str(state_dir)],
                input=json.dumps(dict(envelope, content_sha256="0" * 64)),
                capture_output=True, text=True, env=env, timeout=15,
            )
            assert conflict.returncode != 0
            first = queue("claim", "--worker", "first", "--ttl", "30", "--capability", cap)["lease"]
            assert shadow("status")["state"] == "leased"
            stale = dict(envelope, lease_id=first["lease_id"], worker_id="first",
                         epoch=first["epoch"], attempt=first["attempt"], outcome="not_run", trusted=False)
            if envelope["bench_id"] == "parity-725":
                clock += 31
                assert queue("reap")["requeued"] == [req_id]
            else:
                fault = dict(stale, outcome="infra_fault", failure_class="environment")
                assert queue("complete", payload=fault)["status"] == "requeued"
            assert shadow("status")["state"] == "queued"
            lease = queue("claim", "--worker", "e2e-offline-worker", "--ttl", "30", "--capability", cap)["lease"]
            assert lease["epoch"] > first["epoch"] and lease["attempt"] == 2
            assert len(lease["lease_id"]) == 22 and lease["lease_id"].startswith("lease-")
            late = subprocess.run(
                [str(bin_path), "complete", "--state-dir", str(state_dir), "--now", str(clock)],
                input=json.dumps(stale), capture_output=True, text=True, env=env, timeout=15,
            )
            assert late.returncode != 0

            clock += 5
            renewed = queue("renew", "--request-id", req_id, "--lease-id", lease["lease_id"],
                            "--worker", "e2e-offline-worker", "--ttl", "30")
            assert renewed["status"] == "renewed"

            # Offline mode must reject forged passed receipts and never persist trusted_executor.
            clock += 5
            forged_pass = {
                **envelope,
                "lease_id": lease["lease_id"],
                "worker_id": "e2e-offline-worker",
                "epoch": lease["epoch"],
                "attempt": lease["attempt"],
                "outcome": "passed",
                "trusted": True,
            }
            denied = subprocess.run(
                [str(bin_path), "complete", "--state-dir", str(state_dir), "--now", str(clock)],
                input=json.dumps(forged_pass),
                env=env,
                text=True,
                capture_output=True,
            )
            if denied.returncode == 0:
                raise CrossRepoMismatchError(
                    f"verifier/offline-reject/{req_id}",
                    "offline verifier accepted a forged passed verdict",
                )
            queue_text = (state_dir / "queue.json").read_text(encoding="utf-8")
            if "trusted_executor" in queue_text:
                raise CrossRepoMismatchError(
                    f"verifier/trust-leak/{req_id}",
                    "trusted_executor leaked into queue.json",
                )

            clock += 1
            done = queue("complete", payload=dict(forged_pass, outcome="not_run", trusted=False))
            assert done["status"] == "completed"
            assert done["receipt"]["outcome"] == "not_run"
            assert done["receipt"]["content_sha256"] == envelope["content_sha256"]
            assert shadow("status") == {
                "request_id": req_id, "state": "completed", "attempts": 2,
                "outcome": "not_run", "verification_status": "unverified",
            }
            # A missing verifier must fail locally without mutating either PM work.
            unavailable = dict(json.loads(scope.read_text(encoding="utf-8")),
                               verifier=str(state_dir.resolve() / "missing"))
            scope.write_text(json.dumps(unavailable), encoding="utf-8")
            down = subprocess.run(
                [str(bridge), "status", str(scope), envelope["delivery_id"]],
                env=dict(env, PM_SHADOW_TOKEN=f"Ada-{secret}"),
                capture_output=True, text=True, timeout=40,
            )
            assert down.returncode != 0 and "verifier unavailable" in down.stderr
            assert secret not in down.stdout + down.stderr
            settled_requests.append(label)
            clock += 10

    return {
        "offline_examples_verified": True,
        "forged_passed_rejected_offline": True,
        "settled_not_run_requests": settled_requests,
    }


def verify_git_pin(repo_dir: Path, expected_commit: str, label: str, allow_unpinned: bool) -> str:
    actual = subprocess.check_output(
        ["git", "-C", str(repo_dir), "rev-parse", "HEAD"], text=True
    ).strip()
    if not allow_unpinned and actual != expected_commit:
        raise CrossRepoMismatchError(
            f"git-pin/{label}",
            f"expected HEAD {expected_commit}, got {actual}",
        )
    if not allow_unpinned and subprocess.check_output(
        ["git", "-C", str(repo_dir), "status", "--porcelain=v1", "--untracked-files=all"]
    ):
        raise CrossRepoMismatchError(f"git-pin/{label}", "checkout has local changes")
    return actual


def verify_lean_draft(text: str, digest: str, delivery_id: str, expected_template: str) -> str:
    """Check the wire bytes, then mask only this run's source UUID for comparison."""
    step = "draft/lean4-proof"
    if sha256_bytes(text.encode("utf-8")) != digest:
        raise CrossRepoMismatchError(step, "draft content digest mismatch")
    try:
        payload = json.loads(text)
    except json.JSONDecodeError as exc:
        raise CrossRepoMismatchError(step, "draft is not JSON") from exc
    source = payload.get("source") if isinstance(payload, dict) else None
    marker = f'"delivery_id":"{delivery_id}"'
    if not isinstance(source, dict) or source.get("delivery_id") != delivery_id or text.count(marker) != 1:
        raise CrossRepoMismatchError(step, "expected exactly one reference to the live source delivery")
    template = text.replace(marker, '"delivery_id":"00000000-0000-0000-0000-000000000000"')
    actual = sha256_bytes(template.encode("utf-8"))
    if actual != expected_template:
        raise CrossRepoMismatchError(step, f"expected template {expected_template}, got {actual}")
    return actual


def check_lean_pause(
    base: str, secret: str, *,
    new_probe: dict[str, Any], new_theorem: dict[str, Any],
    theorem: dict[str, Any], source: dict[str, Any], draft: dict[str, Any],
    submission: dict[str, Any], receipt: dict[str, Any],
) -> None:
    """Pause the target bench on the same Host, retaining both sides of the reference."""
    call = partial(http_call, base, secret)

    def toggle(bench: str, revision: int, enabled: bool) -> None:
        binding = call(
            "Plan", "PUT", f"/alpha/benches/{bench}",
            {"expected_revision": revision, "enabled": enabled},
        )
        if binding["revision"] != revision + 1 or binding["enabled"] is not enabled:
            raise CrossRepoMismatchError("lean-pause/" + bench, "unexpected binding revision or state")

    def history(enabled: bool) -> None:
        if call("Ada", "POST", "/alpha/work/theorem/deliveries", submission) != receipt:
            raise CrossRepoMismatchError("lean-pause/replay", "draft replay changed the receipt")
        if call("Ada", "GET", "/alpha/work/theorem") != dict(theorem, enabled=enabled):
            raise CrossRepoMismatchError("lean-pause/theorem", "work, reference or events changed")
        for actor, label, expected in (("Plan", "draft", draft), ("Ada", "source", source)):
            if call(actor, "GET", f"/alpha/deliveries/{expected['delivery_id']}") != expected:
                raise CrossRepoMismatchError("lean-pause/" + label, "historical delivery changed")

    toggle("parity-725", 2, True)
    # The source is already linked to the original theorem. Use independent work
    # so that only the binding state can block a new creation or claim.
    independent = {k: v for k, v in new_theorem.items() if k != "source"}
    call("Plan", "POST", "/alpha/work", dict(independent, work_id="lean-waiting"))
    toggle("lean4-proof", 1, False)
    claim = {"work_version": 1, "expected_epoch": 0}
    waiting = "/alpha/work/lean-waiting/claim"
    blocked = dict(independent, work_id="lean-blocked")
    for actor, path, body in (
        ("Plan", "/alpha/work", blocked),
        ("Ada", waiting, claim),
    ):
        if call(actor, "POST", path, body, expected_status=409)["error"] != "bench_paused":
            raise CrossRepoMismatchError("lean-pause/block", f"unexpected rejection at {path}")
    call("Ada", "GET", "/alpha/work/lean-blocked", expected_status=404)

    # Retry the exact creation that was denied while 725 was paused.
    call("Plan", "POST", "/alpha/work", new_probe)
    probe_lease = call("Author", "POST", f"/alpha/work/{new_probe['work_id']}/claim", claim)
    if probe_lease["holder_id"] != "Author" or probe_lease["lease_epoch"] != 1:
        raise CrossRepoMismatchError("lean-pause/725", "expected the first probe lease")
    history(False)

    toggle("lean4-proof", 2, True)
    call("Plan", "POST", "/alpha/work", blocked)
    lease = call("Ada", "POST", waiting, claim)
    if lease["holder_id"] != "Ada" or lease["lease_epoch"] != 1:
        raise CrossRepoMismatchError("lean-pause/resume", "expected the first waiting work lease")
    history(True)


def run_e2e(args: argparse.Namespace) -> dict[str, Any]:
    if not __debug__:
        raise RuntimeError("run the regression with Python assertions enabled")
    pin_path = Path(args.pin_file)
    pin = load_pin(pin_path)
    pm_commit = subprocess.check_output(["git", "-C", str(ROOT), "rev-parse", "HEAD"], text=True).strip()
    b725 = pin["bench_725"]
    blean = pin["bench_lean4"]
    bench_725 = Path(args.bench_725).resolve()
    bench_lean4 = Path(args.bench_lean4).resolve()
    host_bin = Path(args.host).resolve()
    if not host_bin.is_file():
        raise FileNotFoundError(f"pm-host binary not found: {host_bin}")

    # Step 1: Verify pinned commits & byte-exact manifests.
    pin_725_sha = verify_git_pin(bench_725, b725["commit"], "bench-725", args.allow_unpinned)
    pin_lean_sha = verify_git_pin(bench_lean4, blean["commit"], "bench-lean4", args.allow_unpinned)
    pin_verifier_sha: str | None = None
    verifier_dir: Path | None = None
    if args.verifier:
        verifier_dir = Path(args.verifier).resolve()
        pin_verifier_sha = verify_git_pin(
            verifier_dir, pin["verifier"]["commit"], "verifier", args.allow_unpinned
        )

    manifest_725_bytes = (bench_725 / b725["manifest_path"]).read_bytes()
    manifest_lean_bytes = (bench_lean4 / blean["manifest_path"]).read_bytes()
    manifest_725 = verify_manifest_bytes(
        bench_key="parity-725",
        actual_bytes=manifest_725_bytes,
        expected_fixture_bytes=(ROOT / b725["pm_manifest_fixture"]).read_bytes(),
        expected_sha256=b725["manifest_sha256"],
        expected_bench_id=b725["bench_id"],
        expected_version=b725["manifest_version"],
    )
    manifest_lean = verify_manifest_bytes(
        bench_key="lean4-proof",
        actual_bytes=manifest_lean_bytes,
        expected_fixture_bytes=(ROOT / blean["pm_manifest_fixture"]).read_bytes(),
        expected_sha256=blean["manifest_sha256"],
        expected_bench_id=blean["bench_id"],
        expected_version=blean["manifest_version"],
    )
    print("[1/8] Pinned commits & bench.json manifests verified.", flush=True)

    # Step 2: Run Bench-725 as an isolated process (+ P0-B delivery/recovery suite) before touching PM.
    report_725_bytes = run_bench_725_process(bench_725, pin)
    run_bench_725_delivery_recovery_tests(bench_725)
    report_725 = verify_report_excerpt(
        actual_bytes=report_725_bytes,
        expected_fixture_bytes=(ROOT / b725["pm_report_fixture"]).read_bytes(),
        expected=b725["expected"],
    )
    report_725_text = report_725_bytes.decode("utf-8")
    print("[2/8] Isolated Bench-725 probe produced exact deterministic excerpt.", flush=True)

    with ExitStack() as stack:
        dsn = args.database_url or docker_postgres(stack)

        # Step 3: Migrate empty PG16 and start standalone pm-host.
        migrate_env = {
            **{k: os.environ[k] for k in ("PATH", "SYSTEMROOT") if k in os.environ},
            "PROOFMESH_DATABASE_URL": dsn,
        }
        if args.schema:
            migrate_env["PROOFMESH_RUST_PG_SCHEMA"] = args.schema
        subprocess.run([str(host_bin), "--migrate"], env=migrate_env, check=True)
        secret = secrets.token_hex(8)
        proc, base = start_pm_host(
            host_bin=host_bin,
            dsn=dsn,
            routes="health,runtime,projects",
            secret=secret,
            schema=args.schema,
        )
        stack.callback(stop_proc, proc)
        print("[3/8] PostgreSQL 16 migrated & standalone pm-host started.", flush=True)

        # Step 4: Dual projects & dual bindings (alpha & beta).
        alpha_req = {"project_id": "alpha", "title": "Alpha Cross-Repo Pilot", "members": ["Author", "Ada", "Worker"]}
        beta_req = {"project_id": "beta", "title": "Beta Isolation Project", "members": ["Author"]}
        assert http_call(base, secret, "Plan", "POST", "", alpha_req)["owner_id"] == "Plan"
        assert http_call(base, secret, "Plan", "POST", "", beta_req)["owner_id"] == "Plan"
        for proj in ("alpha", "beta"):
            http_call(
                base,
                secret,
                "Plan",
                "PUT",
                f"/{proj}/benches/parity-725",
                {"expected_revision": 0, "enabled": True, "manifest": manifest_725},
            )
            http_call(
                base,
                secret,
                "Plan",
                "PUT",
                f"/{proj}/benches/lean4-proof",
                {"expected_revision": 0, "enabled": True, "manifest": manifest_lean},
            )
        print("[4/8] Projects alpha & beta created with dual workbench bindings.", flush=True)

        # Step 5: Probe work -> claim -> 24x concurrent submit -> conflict -> self-review 403 -> Plan accept.
        http_call(
            base,
            secret,
            "Plan",
            "POST",
            "/alpha/work",
            {
                "work_id": "probe",
                "bench_id": "parity-725",
                "manifest_version": b725["manifest_version"],
                "kind": "hypothesis_probe",
                "title": "Run reflection_small explore probe up to 1006",
                "spec": {
                    "max_n": 1006,
                    "split": "explore",
                    "config_sha256": report_725["config_sha256"],
                },
            },
        )
        claim_probe = http_call(
            base,
            secret,
            "Author",
            "POST",
            "/alpha/work/probe/claim",
            {"work_version": 1, "expected_epoch": 0},
        )
        assert claim_probe["lease_epoch"] == 1
        submit_probe_body = {
            "work_version": 1,
            "lease_epoch": 1,
            "request_id": "p0a-probe-req-1",
            "kind": "probe_report",
            "input_fingerprint": f"sha256:{report_725['config_sha256']}",
            "config_sha256": report_725["config_sha256"],
            "evidence_level": "numerical",
            "content": report_725_text,
        }
        probe_receipt = concurrent_post(
            base,
            secret,
            "Author",
            "/alpha/work/probe/deliveries",
            submit_probe_body,
            total=pin["concurrency"]["requests"],
            workers=pin["concurrency"]["workers"],
        )
        assert probe_receipt["content_sha256"] == b725["expected"]["content_sha256"]
        probe_delivery_id = probe_receipt["delivery_id"]
        probe_path = f"/alpha/deliveries/{probe_delivery_id}"

        # Same request_id with 1-byte different content must 409.
        conflict_body = dict(submit_probe_body, content=report_725_text + " ")
        conflict_resp = http_call(
            base,
            secret,
            "Author",
            "POST",
            "/alpha/work/probe/deliveries",
            conflict_body,
            expected_status=409,
        )
        assert conflict_resp["error"] == "request_id_conflict"

        # Self-review forbidden.
        self_rev = http_call(
            base,
            secret,
            "Author",
            "POST",
            f"/alpha/deliveries/{probe_delivery_id}/review",
            {"version": 1, "decision": "accepted", "note": "self-review must fail"},
            expected_status=403,
        )
        assert self_rev["error"] == "self_review_forbidden"

        # Non-author acceptance by Plan.
        review_resp = http_call(
            base,
            secret,
            "Plan",
            "POST",
            f"/alpha/deliveries/{probe_delivery_id}/review",
            {
                "version": 1,
                "decision": "accepted",
                "note": "Accepted negative finding record for Lean follow-up.",
            },
        )
        assert review_resp["review_status"] == "accepted"
        assert review_resp["reviewer_id"] == "Plan"
        print("[5/8] Probe 24x concurrent replay, conflict guard, and non-author review verified.", flush=True)

        probe_work = http_call(base, secret, "Author", "GET", "/alpha/work/probe")
        check_events(probe_work, ["work.created", "work.claimed", "delivery.submitted", "delivery.accepted"])
        assert probe_work["status"] == "ACCEPTED" and probe_work["delivery_id"] == probe_delivery_id

        # Step 6: Cross-bench Lean work creation (24x concurrent) + isolation + pause parity-725.
        theorem_body = {
            "work_id": "theorem",
            "bench_id": "lean4-proof",
            "manifest_version": blean["manifest_version"],
            "kind": "theorem_node",
            "title": "Sample gap decomposition follow-up",
            "spec": {
                "target": "sample_gap_parity",
                "samples": [1000, 1002],
                "note": "Synthetic cross-repo reference; does not solve the analytic gap.",
            },
            "source": {"delivery_id": probe_delivery_id, "version": probe_receipt["version"]},
        }
        theorem_receipt = concurrent_post(
            base,
            secret,
            "Plan",
            "/alpha/work",
            theorem_body,
            total=pin["concurrency"]["requests"],
            workers=pin["concurrency"]["workers"],
        )
        assert theorem_receipt["work_id"] == "theorem"

        theorem_initial = http_call(base, secret, "Ada", "GET", "/alpha/work/theorem")
        check_events(theorem_initial, ["work.created"])
        assert theorem_initial["status"] == "OPEN"
        assert theorem_initial["verification_status"] == "unverified"
        assert theorem_initial["source"]["delivery_id"] == probe_delivery_id
        assert theorem_initial["source"]["version"] == 1
        assert theorem_initial["source"]["evidence_level"] == "numerical"
        assert theorem_initial["source"]["content_sha256"] == b725["expected"]["content_sha256"]
        assert theorem_initial["source"]["reviewer_id"] == "Plan"

        # Cross-project beta isolation (read & reference both 404).
        assert (
            http_call(
                base, secret, "Author", "GET", f"/beta/deliveries/{probe_delivery_id}", expected_status=404
            )["error"]
            == "project_resource_not_found"
        )
        assert (
            http_call(
                base, secret, "Plan", "POST", "/beta/work", theorem_body, expected_status=404
            )["error"]
            == "project_resource_not_found"
        )

        # Pause parity-725 in alpha; new parity-725 work must fail, Lean work continues.
        pause_resp = http_call(
            base,
            secret,
            "Plan",
            "PUT",
            "/alpha/benches/parity-725",
            {"expected_revision": 1, "enabled": False},
        )
        assert pause_resp["revision"] == 2 and pause_resp["enabled"] is False
        new_probe = {
            "work_id": "probe-2",
            "bench_id": "parity-725",
            "manifest_version": b725["manifest_version"],
            "kind": "hypothesis_probe",
            "title": "Blocked while paused",
            "spec": {"max_n": 1006},
        }
        paused_err = http_call(base, secret, "Plan", "POST", "/alpha/work", new_probe, expected_status=409)
        assert paused_err["error"] == "bench_paused"
        print("[6/8] Referenced Lean work created (OPEN/unverified/numerical), beta isolated, 725 paused.", flush=True)

        # Step 7: Ada reads source delivery, verifies SHA-256, runs isolated Bench-Lean4 process, submits draft.
        fetched_source = http_call(base, secret, "Ada", "GET", probe_path)
        source = theorem_initial["source"]
        for key in ("project_id", "work_id", "delivery_id", "version", "content_sha256",
                    "reviewer_id", "review_status", "verification_status", "evidence_level"):
            if source[key] != fetched_source[key]:
                raise CrossRepoMismatchError("source/" + key, "reference and delivery disagree")
        assert fetched_source["review_status"] == "accepted"
        assert fetched_source["verification_status"] == "unverified"
        assert sha256_bytes(fetched_source["content"].encode("utf-8")) == b725["expected"]["content_sha256"]

        lean4_plan = run_bench_lean4_process(bench_lean4, pin, fetched_source, probe_delivery_id)
        child_ids = [c["node_id"] for c in lean4_plan["children"]]
        if child_ids != blean["expected_children"]:
            raise CrossRepoMismatchError(
                "lean4/expand_skeleton",
                f"expected children {blean['expected_children']}, got {child_ids}",
            )
        draft_text = lean4_plan["content"]
        draft_sha = lean4_plan["content_sha256"]
        draft_config_sha = lean4_plan["config_sha256"]
        draft_template = verify_lean_draft(
            draft_text, draft_sha, probe_delivery_id, blean["expected_draft_template_sha256"]
        )
        leaf_template = verify_lean_draft(
            lean4_plan["leaf_content"], lean4_plan["leaf_draft_sha256"],
            probe_delivery_id, blean["expected_leaf_template_sha256"],
        )

        claim_theorem = http_call(
            base,
            secret,
            "Ada",
            "POST",
            "/alpha/work/theorem/claim",
            {"work_version": 1, "expected_epoch": 0},
        )
        assert claim_theorem["lease_epoch"] == 1

        submit_draft_body = {
            "work_version": 1,
            "lease_epoch": 1,
            "request_id": "p0e-lean4-draft-1",
            "kind": "decomposition",
            "input_fingerprint": lean4_plan["input_fingerprint"],
            "config_sha256": draft_config_sha,
            "evidence_level": lean4_plan["evidence_level"],
            "content": draft_text,
        }
        draft_receipt = concurrent_post(
            base,
            secret,
            "Ada",
            "/alpha/work/theorem/deliveries",
            submit_draft_body,
            total=pin["concurrency"]["requests"],
            workers=pin["concurrency"]["workers"],
        )
        assert draft_receipt["content_sha256"] == draft_sha
        draft_delivery_id = draft_receipt["delivery_id"]

        theorem_after = http_call(base, secret, "Ada", "GET", "/alpha/work/theorem")
        check_events(theorem_after, ["work.created", "work.claimed", "delivery.submitted"])
        assert theorem_after["source"] == source
        assert theorem_after["status"] == "SUBMITTED"
        assert theorem_after["verification_status"] == "unverified"
        assert theorem_after["delivery_id"] == draft_delivery_id
        assert theorem_after["source"]["evidence_level"] == "numerical"

        fetched_draft = http_call(base, secret, "Plan", "GET", f"/alpha/deliveries/{draft_delivery_id}")
        assert fetched_draft["review_status"] == "pending"
        assert fetched_draft["verification_status"] == "unverified"
        assert fetched_draft["content_sha256"] == draft_sha
        assert fetched_draft["content"] == draft_text
        print("[7/8] Isolated Bench-Lean4 expanded 2 sample gaps & submitted planning draft (SUBMITTED/pending/unverified).", flush=True)

        # Step 8: Disable projects route -> local 404 -> re-enable & verify replay.
        stop_proc(proc)
        proc_off, base_off = start_pm_host(
            host_bin=host_bin,
            dsn=dsn,
            routes="health,runtime",
            secret=secret,
            schema=args.schema,
        )
        stack.callback(stop_proc, proc_off)
        disabled_resp = http_call(base_off, secret, "Plan", "GET", "/alpha", expected_status=404)
        assert disabled_resp["error"] == "project_route_not_found"

        stop_proc(proc_off)
        proc_on, base_on = start_pm_host(
            host_bin=host_bin,
            dsn=dsn,
            routes="health,runtime,projects",
            secret=secret,
            schema=args.schema,
        )
        stack.callback(stop_proc, proc_on)
        restored_work = http_call(base_on, secret, "Ada", "GET", "/alpha/work/theorem")
        assert restored_work["status"] == "SUBMITTED"
        assert restored_work["delivery_id"] == draft_delivery_id
        replayed_draft = http_call(base_on, secret, "Ada", "POST", "/alpha/work/theorem/deliveries", submit_draft_body)
        assert replayed_draft == draft_receipt
        replayed_probe = http_call(base_on, secret, "Author", "POST", "/alpha/work/probe/deliveries", submit_probe_body)
        replayed_theorem = http_call(base_on, secret, "Plan", "POST", "/alpha/work", theorem_body)
        if replayed_probe != probe_receipt or replayed_theorem != theorem_receipt:
            raise CrossRepoMismatchError("restore/receipts", "replay changed a receipt")
        if http_call(base_on, secret, "Ada", "GET", probe_path) != fetched_source:
            raise CrossRepoMismatchError("restore/source", "replay changed the source delivery")
        if http_call(base_on, secret, "Ada", "GET", "/alpha/work/theorem") != theorem_after:
            raise CrossRepoMismatchError("restore/theorem", "replay changed the Lean work")
        # Only the bench's enabled flag changed when parity-725 was paused.
        restored_probe = http_call(base_on, secret, "Author", "GET", "/alpha/work/probe")
        if restored_probe != dict(probe_work, enabled=False):
            raise CrossRepoMismatchError("restore/probe", "replay changed the probe work")
        check_lean_pause(
            base_on, secret, new_probe=new_probe, new_theorem=theorem_body,
            theorem=theorem_after, source=fetched_source, draft=fetched_draft,
            submission=submit_draft_body, receipt=draft_receipt,
        )

        verifier_summary: dict[str, Any] | None = None
        if verifier_dir is not None:
            live_envelopes = [
                {
                    "schema_version": 1,
                    "request_id": "e2e-verify-725-1",
                    "project_id": "alpha",
                    "bench_id": "parity-725",
                    "manifest_version": b725["manifest_version"],
                    "work_id": "probe",
                    "work_version": 1,
                    "delivery_id": probe_delivery_id,
                    "capability": "lab725:holdout-check",
                    "environment_id": "e2e-offline-v1",
                    "content_sha256": probe_receipt["content_sha256"],
                },
                {
                    "schema_version": 1,
                    "request_id": "e2e-verify-lean4-1",
                    "project_id": "alpha",
                    "bench_id": "lean4-proof",
                    "manifest_version": blean["manifest_version"],
                    "work_id": "theorem",
                    "work_version": 1,
                    "delivery_id": draft_delivery_id,
                    "capability": "lean4:l1-glue",
                    "environment_id": "e2e-offline-v1",
                    "content_sha256": draft_sha,
                },
            ]
            verifier_summary = run_verifier_offline_checks(verifier_dir, pin, live_envelopes, base_on, secret)
            assert http_call(base_on, secret, "Ada", "GET", "/alpha/work/theorem") == theorem_after
            assert http_call(base_on, secret, "Author", "GET", "/alpha/work/probe") == probe_work

    tamper_results = run_tamper_negative_checks(pin, manifest_725_bytes, report_725_bytes)
    verifier_state = "passed" if verifier_dir is not None else "skipped"
    print(f"[8/8] Route rollback/restore & tamper checks passed. Offline verifier {verifier_state}.", flush=True)

    summary = {
        "schema_version": 1,
        "issue": pin["issue"],
        "stage": pin["stage"],
        "pins": {
            "pm_checkout": pm_commit,
            "pin_sha256": sha256_bytes(pin_path.read_bytes()),
            "require_clean_benches": not args.allow_unpinned,
            "bench_725": pin_725_sha,
            "bench_lean4": pin_lean_sha,
            "verifier": pin_verifier_sha,
            "manifest_725_sha256": sha256_bytes(manifest_725_bytes),
            "manifest_lean4_sha256": sha256_bytes(manifest_lean_bytes),
        },
        "probe": {
            "content_sha256": probe_receipt["content_sha256"],
            "config_sha256": report_725["config_sha256"],
            "report_sha256": report_725["report_sha256"],
            "samples": report_725["samples"],
            "rough_control_verdict": report_725["rough_control_verdict"],
            "evidence_level": "numerical",
            "review_status": review_resp["review_status"],
            "reviewer_id": review_resp["reviewer_id"],
            "verification_status": fetched_source["verification_status"],
            "p0b_delivery_recovery_passed": True,
        },
        "theorem": {
            "status_initial": theorem_initial["status"],
            "status_after_draft": theorem_after["status"],
            "verification_status": theorem_after["verification_status"],
            "source_evidence_level": theorem_after["source"]["evidence_level"],
            "lean4_children": child_ids,
            "lean4_config_sha256": draft_config_sha,
            "lean4_draft_template_sha256": draft_template,
            "lean4_leaf_template_sha256": leaf_template,
            "lean4_draft_sha256": draft_sha,
            "lean4_leaf_draft_sha256": lean4_plan["leaf_draft_sha256"],
            "lean4_draft_review_status": fetched_draft["review_status"],
        },
        "verifier": verifier_summary,
        "checks": {
            "concurrent_replays_per_stage": pin["concurrency"]["requests"],
            "concurrency_workers": pin["concurrency"]["workers"],
            "cross_project_beta_404": True,
            "pause_725_blocks_new_work": True,
            "lean_pause_and_resume": True,
            "route_disable_404_zero_fallback": True,
            "route_restore_replay_consistent": True,
            "unique_event_history": True,
            "source_fields_match_delivery": True,
            **tamper_results,
        },
    }
    return summary


def comparable_summary(summary: dict[str, Any]) -> dict[str, Any]:
    """Keep every stable field, including both independently verified templates."""
    if not isinstance(summary, dict) or summary.get("stage") != "P0-E":
        raise CrossRepoMismatchError("repeat/stage", "expected a P0-E summary")
    pins = summary.get("pins")
    if (
        not isinstance(pins, dict)
        or pins.get("require_clean_benches") is not True
        or not all(pins.get(k) for k in ("pm_checkout", "bench_725", "bench_lean4", "verifier"))
    ):
        raise CrossRepoMismatchError("repeat/pins", "repeat requires fixed four-repo inputs")
    checks = summary.get("checks")
    if not isinstance(checks, dict) or checks.get("lean_pause_and_resume") is not True:
        raise CrossRepoMismatchError("repeat/checks", "missing Lean target pause and recovery")
    verifier = summary.get("verifier")
    if not isinstance(verifier, dict) or verifier.get("offline_examples_verified") is not True:
        raise CrossRepoMismatchError("repeat/verifier", "missing offline verifier checks")
    theorem = summary.get("theorem")
    if not isinstance(theorem, dict):
        raise CrossRepoMismatchError("repeat/theorem", "missing Lean results")
    stable = theorem.copy()
    for raw, template in (
        ("lean4_draft_sha256", "lean4_draft_template_sha256"),
        ("lean4_leaf_draft_sha256", "lean4_leaf_template_sha256"),
    ):
        for field in (raw, template):
            value = theorem.get(field)
            if not isinstance(value, str) or len(value) != 64 or any(c not in "0123456789abcdef" for c in value):
                raise CrossRepoMismatchError("repeat/theorem/" + field, "expected a SHA-256 digest")
        # verify_lean_draft checked the original bytes and delivery ID in each run.
        # Only the copy used in the comparison omits these two digests.
        del stable[raw]
    return {**summary, "theorem": stable}


def check_repeat(first: dict[str, Any], second: dict[str, Any]) -> None:
    """Report the divergent section without printing any raw field values."""
    left, right = comparable_summary(first), comparable_summary(second)
    for section in sorted(left.keys() | right.keys()):
        if (
            section not in left or section not in right
            or json.dumps(left[section], sort_keys=True) != json.dumps(right[section], sort_keys=True)
        ):
            raise CrossRepoMismatchError("repeat/" + section, "summaries differ between clean runs")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run #886 P0-E cross-repo workbench regression.")
    parser.add_argument("--host", required=True, help="Path to compiled pm-host binary")
    parser.add_argument("--bench-725", required=True, help="Path to ProofMesh-Bench-725 checkout")
    parser.add_argument("--bench-lean4", required=True, help="Path to ProofMesh-Bench-Lean4 checkout")
    parser.add_argument("--verifier", help="Optional path to ProofMesh-Verifier checkout")
    parser.add_argument("--database-url", help="Empty PostgreSQL 16 DSN (starts docker postgres:16-alpine if omitted)")
    parser.add_argument("--schema", help="Optional PostgreSQL schema for pm-host")
    parser.add_argument("--pin-file", default=str(DEFAULT_PIN_FILE), help="Path to versioned cross-repo pin JSON")
    parser.add_argument("--output-json", help="Optional path to write redacted summary JSON")
    parser.add_argument("--allow-unpinned", action="store_true", help="Allow changed commits or working trees for local diagnosis")
    parser.add_argument("--compare-with", help="Compare this four-repo run with an earlier redacted JSON result")
    args = parser.parse_args(argv)
    if args.compare_with and (not args.verifier or args.allow_unpinned):
        parser.error("--compare-with requires --verifier and clean pinned checkouts")
    baseline = None
    if args.compare_with:
        prior = Path(args.compare_with)
        if args.output_json and Path(args.output_json).exists() and prior.samefile(args.output_json):
            parser.error("--compare-with and --output-json must be different files")
        baseline = json.loads(prior.read_text(encoding="utf-8"))
        comparable_summary(baseline)

    summary = run_e2e(args)
    rendered = json.dumps(summary, sort_keys=True, indent=2, ensure_ascii=False) + "\n"
    if args.output_json:
        Path(args.output_json).write_text(rendered, encoding="utf-8")
    if baseline is not None:
        check_repeat(baseline, summary)
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
