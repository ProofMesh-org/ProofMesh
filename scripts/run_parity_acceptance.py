#!/usr/bin/env python3
"""Reproducible #317 acceptance: two Python Host fixtures over one throwaway schema.

Boots two ProofMesh Host instances against a single throwaway PostgreSQL schema
(random local fixture tokens, schema dropped at the end) and runs the #317
acceptance chain in order:

1. the #326 contract checker against BOTH fixture Hosts (fixture sanity),
2. `read_load` baseline against Host A, anonymous and with a member token,
3. `parity_run` dual run, Host A vs Host B, with member and verifier tokens,
4. resource metrics for the read window: process RSS/CPU delta (Linux only,
   skipped with a notice elsewhere) plus PG active connections and a write
   counter delta for the throwaway schema (#317 DoD item 3; the write delta is
   recorded as-is, not gated -- background reconciler writes are reported
   honestly instead of silently passing).

Every check step must exit zero; the first non-zero exit aborts the run.

Env:
    PROOFMESH_DATABASE_URL   required PostgreSQL URL (schema is throwaway)
    BENCH_OPS                per-route op count for read_load (default 10)
    PARITY_SCHEMA_PREFIX     throwaway schema prefix (default pm_parity)
    BENCH_RELEASE            any non-empty value runs the Rust drivers with
                             `cargo run --release` (release-caliber baselines;
                             debug and release numbers are not comparable)

Tokens are random local fixtures following the same convention as
tests/test_host_http_contract.py; nothing here touches real credentials.

@author 署名：406464 — 大肥鱼 @ DeepSeek Harness
"""

import os
import secrets
import subprocess
import sys
from contextlib import closing
from pathlib import Path
from threading import Thread

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO))

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import TASK, seed_demo
from proofmesh.pg import temporary_schema
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier

RUST = REPO / "rust"


def serve(db, tokens):
    service = ProofMeshService(db, Verifier("mock"))
    host = ProofMeshHTTPServer(
        ("127.0.0.1", 0),
        service,
        tokens=tokens,
        public_dashboard=True,
        public_live_cache_seconds=30,
    )
    thread = Thread(target=host.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
    thread.start()
    return host


def cargo_cmd(*args):
    cmd = ["cargo", "run", "--quiet", "-p", "pm-bench"]
    if os.environ.get("BENCH_RELEASE"):
        cmd.append("--release")
    return cmd + list(args)


def run(cmd, env, timeout):
    printable = " ".join(str(part) for part in cmd)
    print(f"$ {printable}", flush=True)
    result = subprocess.run([str(part) for part in cmd], env=env, cwd=str(RUST), timeout=timeout)
    print(f"  exit={result.returncode}", flush=True)
    if result.returncode != 0:
        raise SystemExit(f"acceptance step failed: {printable}")
    return result


def pg_snapshot(db, schema):
    """(active connections to this database, write-counter sum for the schema)."""
    with db.transaction(write=False) as conn:
        active = conn.execute(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()"
        ).fetchone()[0]
        writes = conn.execute(
            "SELECT coalesce(sum(n_tup_ins + n_tup_upd + n_tup_del), 0) "
            "FROM pg_stat_user_tables WHERE schemaname = %s",
            (schema,),
        ).fetchone()[0]
    return active, writes


def proc_sample():
    """(VmRSS kB, cpu ticks) from /proc/self; None off Linux."""
    try:
        status = Path("/proc/self/status").read_text()
        rss_kb = int(
            next(line for line in status.splitlines() if line.startswith("VmRSS:")).split()[1]
        )
        ticks = Path("/proc/self/stat").read_text().split()
        return rss_kb, int(ticks[13]) + int(ticks[14])
    except (OSError, StopIteration, ValueError, IndexError):
        return None


def main():
    dsn = os.environ.get("PROOFMESH_DATABASE_URL")
    if not dsn:
        raise SystemExit("PROOFMESH_DATABASE_URL required")
    ops = os.environ.get("BENCH_OPS", "10")
    prefix = os.environ.get("PARITY_SCHEMA_PREFIX", "pm_parity")
    member_token = "pm_" + secrets.token_urlsafe()
    verifier_token = "pm_" + secrets.token_urlsafe()
    tokens = {
        member_token: {"member_id": "parity-member", "role": "prover"},
        verifier_token: {"member_id": "parity-verifier", "role": "verifier"},
    }
    contract_env = {
        **os.environ,
        "PROOFMESH_CONTRACT_MEMBER_TOKEN": member_token,
        "PROOFMESH_CONTRACT_VERIFIER_TOKEN": verifier_token,
        "PROOFMESH_CONTRACT_TASK_ID": TASK,
    }
    checker = REPO / "scripts" / "check_host_contract.py"
    with temporary_schema(dsn, prefix=prefix) as (schema_dsn, schema):
        with closing(ProofMeshDB(schema_dsn, schema=schema)) as db_a, closing(
            ProofMeshDB(schema_dsn, schema=schema)
        ) as db_b:
            seed_demo(ProofMeshService(db_a, Verifier("mock")))
            host_a = serve(db_a, tokens)
            host_b = serve(db_b, tokens)
            base_a = f"http://127.0.0.1:{host_a.server_port}"
            base_b = f"http://127.0.0.1:{host_b.server_port}"
            print(f"host A = {base_a}\nhost B = {base_b}", flush=True)
            try:
                run([sys.executable, checker, "--base-url", base_a], contract_env, 120)
                run([sys.executable, checker, "--base-url", base_b], contract_env, 120)
                pg_before = pg_snapshot(db_a, schema)
                proc_before = proc_sample()
                base_env = {**os.environ, "BENCH_BASE_URL": base_a, "BENCH_OPS": ops}
                run(cargo_cmd("--bin", "read_load"), base_env, 600)
                run(
                    cargo_cmd("--bin", "read_load"),
                    {**base_env, "BENCH_MEMBER_TOKEN": member_token},
                    600,
                )
                run(
                    cargo_cmd("--bin", "parity_run"),
                    {
                        **os.environ,
                        "BENCH_PYTHON_BASE": base_a,
                        "BENCH_RUST_BASE": base_b,
                        "BENCH_MEMBER_TOKEN": member_token,
                        "BENCH_VERIFIER_TOKEN": verifier_token,
                    },
                    300,
                )
                pg_after = pg_snapshot(db_a, schema)
                proc_after = proc_sample()
                if proc_before and proc_after:
                    clock = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
                    rss_delta_mb = (proc_after[0] - proc_before[0]) / 1024.0
                    cpu_s = (proc_after[1] - proc_before[1]) / clock
                    print(
                        f"metrics: proc rss_delta={rss_delta_mb:.1f}MB cpu={cpu_s:.2f}s "
                        f"(host threads live in this process)",
                        flush=True,
                    )
                else:
                    print("metrics: proc rss/cpu skipped (non-Linux)", flush=True)
                print(
                    f"metrics: pg_active={pg_after[0]} (before {pg_before[0]}) "
                    f"pg_write_delta={pg_after[1] - pg_before[1]} "
                    f"(read hot path: 0 writes expected; background reconciler "
                    f"writes are recorded as-is)",
                    flush=True,
                )
            finally:
                host_a.shutdown()
                host_b.shutdown()
    print("acceptance chain green", flush=True)


if __name__ == "__main__":
    main()