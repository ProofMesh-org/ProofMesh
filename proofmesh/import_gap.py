"""Import a gateway lease's public task fields into ProofMesh."""

import argparse
import json
import os
import re
from contextlib import closing
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import Request

from .goldbach_runtime import (
    MODULE,
    GoldbachSyncRuntime,
    NoRedirect,
    module_names,
    proposition,
    task_identifier,
)
from .http_transport import build_opener


def normalize_goldbach_statement(statement):
    """Use ordinary infix spacing for compact Goldbach modulo expressions."""
    if isinstance(statement, str):
        return re.sub(r"([A-Za-z0-9_])%([ \t]*)", r"\1 % ", statement)
    return statement


def load_goldbach_lease(lease_path):
    return public_gap(json.loads(Path(lease_path).read_text(encoding="utf-8"))["gap"])


def public_gap(gap):
    module = gap["module"]
    if not isinstance(module, str) or not MODULE.fullmatch(module):
        raise ValueError("invalid gap module")
    imports = module_names(gap.get("imports", []))
    return dict(task_id=task_identifier(gap["id"]), module_name=module,
                frozen_statement=proposition(normalize_goldbach_statement(gap["statement"]), imports),
                imports=imports)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lease", nargs="?", default=".git/goldbach-lease.json")
    dest = parser.add_mutually_exclusive_group(required=True)
    dest.add_argument("--db")
    dest.add_argument("--url")
    parser.add_argument("--token", default=os.getenv("PROOFMESH_TOKEN"))
    parser.add_argument("--verifier-backend", choices=("lean", "mock"))
    parser.add_argument("--skeleton", metavar="FILE",
                        help="read a task skeleton (direct database imports only support shared_prelude)")
    args = parser.parse_args(argv)
    payload = load_goldbach_lease(args.lease)
    if args.skeleton:
        skeleton = json.loads(Path(args.skeleton).read_text(encoding="utf-8"))
        if not isinstance(skeleton, dict):
            parser.error("--skeleton must contain a JSON object")
        glue_proof = skeleton.get("glue_proof")
        glue_helpers = skeleton.get("glue_helpers", "")
        payload["shared_prelude"] = skeleton.get("shared_prelude", "")
        if args.db:
            if (skeleton.get("child_specs") not in (None, []) or glue_proof is not None
                    or not isinstance(glue_helpers, str) or glue_helpers.strip()):
                parser.error("--db cannot import a decomposed skeleton (child_specs, glue_proof or glue_helpers). "
                             "Use --url with a Host that supports decomposed task creation.")
        else:
            if "child_specs" in skeleton:
                payload["child_specs"] = [{key: child[key] for key in ("node_id", "statement", "imports", "depends_on")
                                           if key in child} for child in skeleton["child_specs"]]
            payload.update(glue_proof=glue_proof, helpers=glue_helpers)
    if args.db:
        from .db import ProofMeshDB
        from .executor import local_verifier
        with closing(ProofMeshDB(args.db)) as db:
            GoldbachSyncRuntime(db, local_verifier(args.verifier_backend)).create_task(
                task_id=payload["task_id"],
                module_name=payload["module_name"],
                frozen_statement=payload["frozen_statement"],
                imports=payload["imports"],
                shared_prelude=payload.get("shared_prelude", ""),
            )
    else:
        if urlsplit(args.url).scheme not in ("http", "https"):
            raise ValueError("--url must be an http(s) endpoint")
        headers = {"Content-Type": "application/json"}
        if args.token:
            headers["Authorization"] = "Bearer " + args.token
        request = Request(args.url, json.dumps(payload).encode(), headers)
        with build_opener(NoRedirect).open(request, timeout=180) as response:
            if not 200 <= response.status < 300:
                raise ValueError(f"task import failed with HTTP {response.status}")
    print(payload["task_id"])


if __name__ == "__main__":
    main()
