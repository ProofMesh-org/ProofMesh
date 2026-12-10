"""Run the standalone HTTP contract checker against a PostgreSQL-backed Host."""

import os
import secrets
import subprocess
import sys
from contextlib import closing
from pathlib import Path
from threading import Thread

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import TASK, seed_demo
from proofmesh.pg import temporary_schema
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def test_host_http_contract():
    member_token = "pm_" + secrets.token_urlsafe()
    verifier_token = "pm_" + secrets.token_urlsafe()
    tokens = {
        member_token: {"member_id": "contract-prover", "role": "prover"},
        verifier_token: {"member_id": "contract-verifier", "role": "verifier"},
    }
    checker = Path(__file__).resolve().parents[1] / "scripts" / "check_host_contract.py"
    with temporary_schema(prefix="pm_http_contract") as (dsn, schema), closing(
        ProofMeshDB(dsn, schema=schema)
    ) as db:
        service = ProofMeshService(db, Verifier("mock"))
        seed_demo(service)
        note = service.post_note(TASK, "This demo note is visible to authenticated members.")["note"]
        assert note in service.get_cluster_live(public=False)["recent_activity"]["recent_notes"]
        with ProofMeshHTTPServer(
            ("127.0.0.1", 0),
            service,
            tokens=tokens,
            public_dashboard=True,
            public_live_cache_seconds=30,
        ) as host:
            base_url = f"http://127.0.0.1:{host.server_port}"
            thread = Thread(target=host.serve_forever, kwargs={"poll_interval": 0.02})
            thread.start()
            try:
                result = subprocess.run(
                    [sys.executable, str(checker), "--base-url", base_url],
                    env={
                        **os.environ,
                        "PROOFMESH_CONTRACT_MEMBER_TOKEN": member_token,
                        "PROOFMESH_CONTRACT_VERIFIER_TOKEN": verifier_token,
                        "PROOFMESH_CONTRACT_TASK_ID": TASK,
                    },
                    capture_output=True,
                    encoding="utf-8",
                    timeout=30 if sys.platform == "win32" else 15,
                )
                assert result.returncode == 0, result.stdout + result.stderr
            finally:
                host.shutdown()
                thread.join()
