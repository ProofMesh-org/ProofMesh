#!/usr/bin/env python3
"""One-command engine-column live probe for the #277 compat matrix.

Boots a single Python Host fixture over a throwaway schema and feeds its URL
plus fixture tokens to scripts/check_compat_matrix.py, so the engine column
runs the #326 contract subset instead of reporting skipped. Tokens are random
local fixtures following the same convention as
tests/test_host_http_contract.py; the schema is dropped at the end.

Env:
    PROOFMESH_DATABASE_URL              required PostgreSQL URL
    PARITY_SCHEMA_PREFIX                throwaway schema prefix (default pm_probe277)

@author 署名：406464 — 大肥鱼 @ DeepSeek Harness
"""

import os
import secrets
import subprocess
import sys
from contextlib import closing
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO))
sys.path.insert(0, str(REPO / "scripts"))

from proofmesh.db import ProofMeshDB
from proofmesh.smoke import seed_demo
from proofmesh.pg import temporary_schema
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from run_parity_acceptance import serve


def main():
    dsn = os.environ.get("PROOFMESH_DATABASE_URL")
    if not dsn:
        raise SystemExit("PROOFMESH_DATABASE_URL required")
    prefix = os.environ.get("PARITY_SCHEMA_PREFIX", "pm_probe277")
    member = "pm_" + secrets.token_urlsafe()
    verifier = "pm_" + secrets.token_urlsafe()
    tokens = {
        member: {"member_id": "probe-member", "role": "prover"},
        verifier: {"member_id": "probe-verifier", "role": "verifier"},
    }
    with temporary_schema(dsn, prefix=prefix) as (schema_dsn, schema):
        with closing(ProofMeshDB(schema_dsn, schema=schema)) as db:
            seed_demo(ProofMeshService(db, Verifier("mock")))
            host = serve(db, tokens)
            driver_code = 1
            try:
                base = f"http://127.0.0.1:{host.server_port}"
                print(f"engine fixture = {base}", flush=True)
                env = {
                    **os.environ,
                    "COMPAT_ENGINE_URL": base,
                    "COMPAT_CONTRACT_MEMBER_TOKEN": member,
                    "COMPAT_CONTRACT_VERIFIER_TOKEN": verifier,
                }
                try:
                    result = subprocess.run(
                        [sys.executable, str(REPO / "scripts" / "check_compat_matrix.py")],
                        env=env,
                        cwd=str(REPO),
                        timeout=300,
                    )
                except subprocess.TimeoutExpired:
                    print("driver timed out after 300s", flush=True)
                else:
                    driver_code = result.returncode
                    print(f"driver exit={driver_code}", flush=True)
            finally:
                host.shutdown()
                host.server_close()
    raise SystemExit(driver_code)


if __name__ == "__main__":
    main()