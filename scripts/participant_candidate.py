"""Prepare a Client patch from the Engine commit tested on dev."""
import argparse
import difflib
import json
import re
import runpy
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PIN = "tests/participant-engine.sha"
TEMPLATE = "proofmesh_client/installers/compose.yml"


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args])


def inputs(revision):
    def read(path):
        return git(ROOT, "show", f"{revision}:{path}")

    verifier = json.loads(read("tests/cross_repo/workbenches-v1.json"))["verifier"]
    if verifier["repo"] != "ProofMesh-org/ProofMesh-Verifier" or not re.fullmatch(
        r"[0-9a-f]{40}", verifier["commit"]
    ):
        raise SystemExit("Invalid Verifier repository or commit")
    # Deliberately exclude the production Client pin and unrelated workbench data.
    return (
        verifier["commit"],
        read("deploy/verifier/compose.yml"),
        read("deploy/verifier/release-tag"),
        read("deploy/verifier/Dockerfile"),
        read("deploy/verifier/participant-entrypoint.sh"),
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--client-root", required=True, type=Path)
    parser.add_argument("--engine-revision", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args()
    revision, client, out = args.engine_revision, args.client_root, args.output_dir
    if git(ROOT, "rev-parse", "HEAD").decode().strip() != revision:
        raise SystemExit("Expected the full tested Engine HEAD")
    candidate = inputs(revision)
    if candidate != inputs("origin/dev"):
        raise SystemExit("Stale candidate: newer participant inputs on Engine dev")
    image = runpy.run_path(str(ROOT / "deploy/production/plan.py"))["plan"](ROOT)["image"]

    # Treat Client as data only. Read blobs without following checkout symlinks.
    base = git(client, "rev-parse", "HEAD").decode().strip()
    pin = git(client, "show", f"{base}:{PIN}")
    if not re.fullmatch(rb"[0-9a-f]{40}\n", pin):
        raise SystemExit("Invalid Client participant-engine.sha")
    template = git(client, "show", f"{base}:{TEMPLATE}")
    verifier, compose, *_ = candidate
    aligned = template == compose and inputs(pin.decode().strip()) == candidate
    out.mkdir(parents=True, exist_ok=True)
    patch = out / "participant-candidate.patch"
    patch.unlink(missing_ok=True)
    status = "already-aligned" if aligned else "patch-required"
    summary = (
        f"status={status}\n\nEngine `{revision}` · Verifier `{verifier}`\n\n"
        f"Client dev `{base}` · `{image}`\n"
    )
    if not aligned:
        with patch.open("wb") as target:
            for name, old, new in [(PIN, pin, (revision + "\n").encode()), (TEMPLATE, template, compose)]:
                for line in difflib.diff_bytes(
                    difflib.unified_diff, old.splitlines(True), new.splitlines(True),
                    fromfile=f"a/{name}".encode(), tofile=f"b/{name}".encode(),
                ):
                    target.write(line)
                    if not line.endswith(b"\n"):
                        target.write(b"\n\\ No newline at end of file\n")
        summary += (
            f"\nDownload `participant-candidate-{revision}` and review the patch on Client dev.\n\n"
            "`git apply --check participant-candidate.patch && git apply participant-candidate.patch`\n"
        )
    (out / "summary.txt").write_text(summary, encoding="utf-8")
    print(summary)


if __name__ == "__main__":
    main()
