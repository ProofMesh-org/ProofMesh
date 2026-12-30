"""Propose static Client pins and offline Compose for an Engine release candidate."""
import argparse
import difflib
import json
import re
import runpy
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CI = ".github/workflows/ci.yml"
TEMPLATE = "proofmesh_client/installers/compose.yml"


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args])


def inputs(revision, *, previous=False):
    def read(path):
        return git(ROOT, "show", f"{revision}:{path}")

    verifier = json.loads(read("tests/cross_repo/workbenches-v1.json"))["verifier"]
    bom = json.loads(read("deploy/production/release.json"))
    # A pre-v2 Client pin can only be compared, never selected as a new candidate.
    legacy = previous and set(bom) == {"client", "web"}
    if (verifier["repo"] != "ProofMesh-org/ProofMesh-Verifier"
            or not re.fullmatch(r"[0-9a-f]{40}", verifier["commit"])
            or (not legacy and verifier["commit"] != bom.get("verifier"))):
        raise SystemExit("Invalid Verifier repository or commit")
    tag = read("deploy/verifier/release-tag").decode().strip()
    if not re.fullmatch(r"participant-v3\.\d+\.\d+", tag):
        raise SystemExit("Expected stable participant release-tag")
    # The stable Client/Web and DEV Client pins are not Worker inputs.
    return (
        verifier["commit"],
        read("deploy/verifier/compose.yml"),
        tuple(map(int, tag.split(".")[1:])),
        None if legacy else bom["goldbach_baseline"],
        read("deploy/verifier/Dockerfile"),
        read("deploy/verifier/participant-entrypoint.sh"),
    )


def checkout_refs(workflow):
    # Match only the known literal checkout layout. Never rewrite engine-smoke.
    jobs = list(re.finditer(rb"(?m)^  participant-smoke:\n(?:^    .*\n|^\n)+", workflow))
    if len(jobs) != 1:
        raise SystemExit("Invalid Client participant-smoke job")
    for repo in (b"ProofMesh", b"ProofMesh-Verifier"):
        pattern = (rb"(?m)^ +repository: ProofMesh-org/" + repo +
                   rb"\n(?: +#[^\n]*\n)* +ref: ([0-9a-f]{40})$")
        matches = list(re.finditer(pattern, jobs[0][0]))
        if len(matches) != 1:
            raise SystemExit(f"Invalid Client static checkout for {repo.decode()}")
        yield jobs[0].start() + matches[0].start(1), matches[0][1].decode()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--client-root", required=True, type=Path)
    parser.add_argument("--engine-revision", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args()
    revision, client, out = args.engine_revision, args.client_root, args.output_dir
    if git(ROOT, "rev-parse", "HEAD").decode().strip() != revision:
        raise SystemExit("Expected the full candidate Engine HEAD")
    candidate = inputs(revision)
    image = runpy.run_path(str(ROOT / "deploy/production/plan.py"))["plan"](ROOT)["image"]

    # Read Client blobs without executing its code or following checkout symlinks.
    base = git(client, "rev-parse", "HEAD").decode().strip()
    workflow = git(client, "show", f"{base}:{CI}")
    template = git(client, "show", f"{base}:{TEMPLATE}")
    (engine_at, pin), (verifier_at, previous) = checkout_refs(workflow)
    old = inputs(pin, previous=True)
    if candidate[2] < old[2]:
        raise SystemExit("Refusing participant downgrade")
    verifier, compose, *_ = candidate
    aligned = template == compose and previous == verifier and old == candidate
    out.mkdir(parents=True, exist_ok=True)
    patch = out / "participant-candidate.patch"
    patch.unlink(missing_ok=True)
    status = "already-aligned" if aligned else "patch-required"
    summary = (
        f"status={status}\n\nEngine `{revision}` · Verifier `{verifier}`\n\n"
        f"Client base `{base}` · `{image}`\n"
    )
    if not aligned:
        updated = workflow
        for start, sha in [(engine_at, revision), (verifier_at, verifier)]:
            updated = updated[:start] + sha.encode() + updated[start + 40:]
        with patch.open("wb") as target:
            for name, before, after in [(CI, workflow, updated), (TEMPLATE, template, compose)]:
                for line in difflib.diff_bytes(
                    difflib.unified_diff, before.splitlines(True), after.splitlines(True),
                    fromfile=f"a/{name}".encode(), tofile=f"b/{name}".encode(),
                ):
                    target.write(line)
                    if not line.endswith(b"\n"):
                        target.write(b"\n\\ No newline at end of file\n")
        summary += (
            f"\nUntested proposal. Review `participant-candidate-{revision}` on the Client base above.\n\n"
            "`git apply --check participant-candidate.patch && git apply participant-candidate.patch`\n"
        )
    (out / "summary.txt").write_text(summary, encoding="utf-8")
    print(summary)


if __name__ == "__main__":
    main()
