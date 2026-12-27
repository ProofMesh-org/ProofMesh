"""Check the actual DEV zipapp embeds the Host participant Compose with its DEV image tag."""
import re
import sys
from pathlib import Path
from zipfile import ZipFile


def check_dev_compose(host_compose, bundle, revision):
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("DEV Engine revision must be a literal 40-character SHA")
    expected, count = re.subn(
        rb"(?m)(^ +image: ghcr.io/proofmesh-org/proofmesh-verifier:)participant-v3\.\d+\.\d+$",
        rb"\1participant-v3-dev-" + revision.encode("ascii"),
        # Client installer_files() canonicalizes checkout CRLF to LF before bundling.
        Path(host_compose).read_bytes().replace(b"\r\n", b"\n"),
    )
    if count != 1:
        raise ValueError("expected exactly one stable Host participant image")
    with ZipFile(bundle) as archive:
        actual = archive.read("proofmesh_client/installers/compose.yml")
    if actual != expected:
        raise ValueError("DEV Client embedded Compose differs from Host candidate Compose")


if __name__ == "__main__":
    check_dev_compose(*sys.argv[1:])
