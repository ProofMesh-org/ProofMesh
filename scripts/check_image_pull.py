#!/usr/bin/env python3
"""Pre-pull speed preflight for a large verifier image (#483).

On restricted networks the GHCR layer blobs are 307-redirected to
``pkg-containers.githubusercontent.com`` and a single stream can collapse to
tens of KB/s, so a multi-GB ``docker pull`` of the participant image is not
practical (every layer stays in ``Waiting``). This probe measures the real
blob throughput of a published image and estimates the total pull time, so a
participant can decide between pulling directly, routing Docker through a
reachable proxy/mirror, or requesting the offline ``docker save`` tarball
described in ``docs/IMAGE_RELEASE.md`` ("受限网络下的大镜像限速").

Everything here is anonymous and read-only: a pull token, the manifest, and a
bounded prefix of the largest layer. No image is pulled and nothing is written.
The token endpoint is the GHCR-style public ``/token?scope=...`` flow; testing
another registry may require a different anonymous-token flow.

Exit codes: 0 = estimated pull is practical (under --max-estimate-minutes);
1 = estimated too slow (use a proxy/mirror or the tarball); 2 = the probe could
not run (network, registry, or manifest problem).
"""

from __future__ import annotations

import argparse
import json
import math
import platform
import sys
import time
import urllib.error
import urllib.request

# Keep in sync with deploy/verifier/compose.yml (the tag that deployment
# actually pulls); tests/test_check_image_pull.py pins this invariant.
DEFAULT_IMAGE = "ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.0.0"
MANIFEST_ACCEPT = ", ".join(
    [
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    ]
)


def local_arch() -> str:
    machine = platform.machine().lower()
    return {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}.get(machine, machine)


def normalize_arch(value: str) -> str:
    """Accept both ``arm64`` and ``linux/arm64`` (and ``linux/arm64/v8``) spellings.

    An empty value falls back to the local machine architecture.
    """
    parts = [part for part in value.split("/") if part and part != "linux"]
    return parts[0] if parts else local_arch()


def parse_image(ref: str, default_registry: str = "ghcr.io"):
    """Split ``[registry/]name[:tag|@digest]`` into (registry, repo, tag, digest).

    ``tag`` is ``None`` when the reference carries no explicit tag, so a
    digest-only reference never prints a misleading ``:latest`` (issue #631
    review, non-blocking item).
    """
    digest = None
    if "@" in ref:
        ref, digest = ref.split("@", 1)
    last = ref.rsplit("/", 1)[-1]
    if ":" in last:
        name_part, tag = ref.rsplit(":", 1)
    else:
        name_part, tag = ref, None
    head = name_part.split("/")[0]
    if "." in head or ":" in head or head == "localhost":
        registry, repo = head, name_part[len(head) + 1:]
    else:
        registry, repo = default_registry, name_part
    return registry, repo, tag, digest


def _open(url: str, headers: dict | None = None, timeout: float = 30.0):
    return urllib.request.urlopen(urllib.request.Request(url, headers=headers or {}), timeout=timeout)


def fetch_token(registry: str, repo: str, timeout: float) -> str:
    """Anonymous pull token. ghcr.io is the target registry; its token endpoint is public.

    The timeout is passed through so a restricted-network user can raise (or
    lower) ``--timeout`` and have it apply to the token request too (issue
    #631 review: the token fetch was pinned to the 30 s default).
    """
    url = f"https://{registry}/token?scope=repository:{repo}:pull"
    with _open(url, timeout=timeout) as reply:
        return json.load(reply)["token"]


def fetch_manifest(registry: str, repo: str, ref: str, token: str, timeout: float):
    url = f"https://{registry}/v2/{repo}/manifests/{ref}"
    headers = {"Authorization": f"Bearer {token}", "Accept": MANIFEST_ACCEPT}
    with _open(url, headers, timeout) as reply:
        return json.load(reply), (reply.headers.get("Content-Type") or "")


def resolve_platform(
    manifest: dict,
    content_type: str,
    registry: str,
    repo: str,
    token: str,
    timeout: float,
    target_platform: str | None = None,
):
    """Return the single-arch v2 manifest for linux/<arch>, dereferencing an index if needed.

    ``target_platform`` accepts ``arm64`` or ``linux/arm64`` spellings and is
    what ``--platform`` resolves to; when it is omitted the local machine
    architecture is used. The CLI flag must reach this function — silently
    probing the local arch while printing the requested one is the regression
    this signature fixes (issue #631 review, blocker 1).
    """
    media = manifest.get("mediaType") or content_type
    is_index = "manifest.list" in media or "image.index" in media or "manifests" in manifest
    if not is_index:
        return manifest
    wanted = normalize_arch(target_platform) if target_platform else local_arch()
    for entry in manifest.get("manifests", []):
        plat = entry.get("platform", {})
        if plat.get("architecture") == wanted and plat.get("os", "linux") == "linux":
            return fetch_manifest(registry, repo, entry["digest"], token, timeout)[0]
    available = ", ".join(
        f"{m.get('platform', {}).get('architecture')}/{m.get('platform', {}).get('os', 'linux')}"
        for m in manifest.get("manifests", [])
    )
    raise ValueError(f"no linux/{wanted} manifest in image index (have: {available or 'none'})")


def probe_throughput(registry: str, repo: str, token: str, digest: str, probe_bytes: int, timeout: float):
    """Download a bounded prefix of one blob and return (bytes, seconds).

    The clock starts before the first read, so every counted byte is also a
    timed byte. The old code started the clock after the first chunk had
    already been read, which skewed the rate high and — on short probes or
    coarse clocks (Windows ~15.6 ms) — could report zero elapsed for a probe
    that did download data (issue #631 review, blocker 2).
    """
    url = f"https://{registry}/v2/{repo}/blobs/{digest}"
    headers = {"Authorization": f"Bearer {token}"}
    read = 0
    with _open(url, headers, timeout) as reply:
        started = time.monotonic()
        while read < probe_bytes:
            chunk = reply.read(min(65536, probe_bytes - read))
            if not chunk:
                break
            read += len(chunk)
        elapsed = time.monotonic() - started
    return read, elapsed


def positive_finite(name: str, value: float) -> float:
    """Reject ``<= 0``, ``nan`` and ``inf`` so a bad flag cannot steer the verdict."""
    if not math.isfinite(value) or value <= 0:
        raise ValueError(f"--{name} must be a finite positive number (got {value!r})")
    return value


def human(n: float) -> str:
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if n < 1024 or unit == "TB":
            return f"{int(n)} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024


def main(argv=None) -> int:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser(
        description="#483 pre-pull speed preflight for a large verifier image (anonymous, read-only)."
    )
    parser.add_argument("--image", default=DEFAULT_IMAGE, help=f"image reference (default: {DEFAULT_IMAGE})")
    parser.add_argument(
        "--platform",
        default=local_arch(),
        help="target architecture, e.g. arm64 or linux/arm64 (default: this machine)",
    )
    parser.add_argument("--probe-mb", type=float, default=4.0, help="probe download size in MiB (default: 4)")
    parser.add_argument(
        "--max-estimate-minutes", type=float, default=30.0, help="verdict threshold in minutes (default: 30)"
    )
    parser.add_argument("--timeout", type=float, default=60.0, help="per-request timeout in seconds (default: 60)")
    args = parser.parse_args(argv)

    registry, repo, tag, digest = parse_image(args.image)
    ref = digest or tag or "latest"
    wanted = normalize_arch(args.platform)
    image_line = f"{registry}/{repo}" + (f":{tag}" if tag else "") + (f"@{digest}" if digest else "")
    print(f"image    : {image_line}")
    print(f"platform : linux/{wanted}")

    try:
        probe_mb = positive_finite("probe-mb", args.probe_mb)
        max_estimate_minutes = positive_finite("max-estimate-minutes", args.max_estimate_minutes)
        timeout = positive_finite("timeout", args.timeout)
        probe_bytes = max(1, int(probe_mb * 1024 * 1024))

        token = fetch_token(registry, repo, timeout)
        manifest, content_type = fetch_manifest(registry, repo, ref, token, timeout)
        manifest = resolve_platform(
            manifest, content_type, registry, repo, token, timeout, args.platform
        )
        layers = manifest.get("layers") or []
        if not layers:
            raise ValueError("manifest carries no layers")
        total = sum(int(layer.get("size", 0)) for layer in layers)
        largest = max(layers, key=lambda layer: int(layer.get("size", 0)))
        print(f"layers   : {len(layers)}, total compressed {human(total)}, largest {human(int(largest['size']))}")

        read, elapsed = probe_throughput(registry, repo, token, largest["digest"], probe_bytes, timeout)
        if read == 0:
            raise ValueError("probe downloaded nothing (registry blocked or blob unreachable)")
        if elapsed <= 0:
            raise ValueError(
                "probe finished faster than the clock resolution; raise --probe-mb to measure throughput"
            )
        speed = read / elapsed
        estimate = total / speed
        print(f"probe    : {human(read)} in {elapsed:.1f}s = {human(speed)}/s")
        print(f"estimate : {human(total)} at this speed ≈ {estimate / 60:.0f} min ({estimate / 3600:.1f} h)")

        if estimate <= max_estimate_minutes * 60:
            print(
                f"verdict  : OK — direct docker pull should finish under {max_estimate_minutes:.0f} min."
            )
            return 0
        print(
            f"verdict  : SLOW — estimated {estimate / 3600:.1f} h "
            f"exceeds the {max_estimate_minutes:.0f} min budget."
        )
        print("           Route Docker through a reachable proxy/mirror, or request the docker-save tarball")
        print("           + SHA-256 (see docs/IMAGE_RELEASE.md, '受限网络下的大镜像限速').")
        return 1
    except urllib.error.HTTPError as exc:
        print(f"registry HTTP {exc.code}: {exc.reason}", file=sys.stderr)
        return 2
    except (urllib.error.URLError, OSError, ValueError, KeyError, json.JSONDecodeError) as exc:
        print(f"preflight could not run: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
