"""Offline unit tests for scripts/check_image_pull.py (#631 review, blocker 3).

The pre-pull probe shipped without a single test, which is exactly how the
ignored ``--platform`` flag slipped through CI. Everything here runs without
network access: the registry surface is faked at the ``_open`` /
``fetch_manifest`` / ``probe_throughput`` boundaries, and the tests assert
the digest that was actually selected, the timeout that was passed through,
and the timing semantics the reviewers asked for.
"""

from __future__ import annotations

import importlib.util
import json
import urllib.error
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / "scripts" / "check_image_pull.py"
COMPOSE_PATH = REPO_ROOT / "deploy" / "verifier" / "compose.yml"

INDEX_MEDIA = "application/vnd.docker.distribution.manifest.list.v2+json"
MANIFEST_MEDIA = "application/vnd.docker.distribution.manifest.v2+json"


def _load_script():
    spec = importlib.util.spec_from_file_location("check_image_pull", SCRIPT_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


script = _load_script()


def dual_arch_index() -> dict:
    return {
        "mediaType": INDEX_MEDIA,
        "manifests": [
            {"platform": {"architecture": "amd64", "os": "linux"}, "digest": "sha256:amd64entry"},
            {"platform": {"architecture": "arm64", "os": "linux"}, "digest": "sha256:arm64entry"},
        ],
    }


def single_arch_manifest(arch: str) -> dict:
    return {
        "mediaType": MANIFEST_MEDIA,
        "layers": [{"digest": f"sha256:layer-{arch}", "size": 4 * 1024 * 1024}],
    }


# ---------------------------------------------------------------------------
# parse_image
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "ref,expected",
    [
        ("ghcr.io/org/img:tag", ("ghcr.io", "org/img", "tag", None)),
        ("org/img", ("ghcr.io", "org/img", None, None)),
        ("localhost:5000/img:v1", ("localhost:5000", "img", "v1", None)),
        ("ghcr.io/org/img@sha256:abc", ("ghcr.io", "org/img", None, "sha256:abc")),
        ("ghcr.io/org/img:tag@sha256:abc", ("ghcr.io", "org/img", "tag", "sha256:abc")),
    ],
)
def test_parse_image(ref: str, expected) -> None:
    assert script.parse_image(ref) == expected


def test_digest_only_ref_has_no_tag() -> None:
    # Issue #631 review, non-blocking item: a digest-only reference must not
    # masquerade as ``:latest@sha256:...``.
    _, _, tag, digest = script.parse_image("ghcr.io/org/img@sha256:abc")
    assert tag is None
    assert digest == "sha256:abc"


# ---------------------------------------------------------------------------
# normalize_arch / resolve_platform — the --platform regression
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "value,expected",
    [
        ("arm64", "arm64"),
        ("linux/arm64", "arm64"),
        ("linux/arm64/v8", "arm64"),
        ("amd64", "amd64"),
        ("linux/amd64", "amd64"),
    ],
)
def test_normalize_arch(value: str, expected: str) -> None:
    assert script.normalize_arch(value) == expected


def test_normalize_arch_empty_falls_back_to_local() -> None:
    assert script.normalize_arch("") == script.local_arch()


def test_resolve_platform_selects_requested_arch_digest(monkeypatch) -> None:
    # The core regression (issue #631 review, blocker 1 + zhu-chen): with a
    # dual-arch index and --platform arm64, the manifest actually fetched
    # must be the arm64 entry — not the local amd64 one.
    calls: list[str] = []

    def fake_fetch(registry: str, repo: str, ref: str, token: str, timeout: float):
        calls.append(ref)
        arch = {"sha256:amd64entry": "amd64", "sha256:arm64entry": "arm64"}[ref]
        return single_arch_manifest(arch), MANIFEST_MEDIA

    monkeypatch.setattr(script, "fetch_manifest", fake_fetch)
    manifest = script.resolve_platform(
        dual_arch_index(), INDEX_MEDIA, "ghcr.io", "org/img", "tok", 30.0, "linux/arm64"
    )
    assert calls == ["sha256:arm64entry"]
    assert manifest["layers"][0]["digest"] == "sha256:layer-arm64"


def test_resolve_platform_default_uses_local_arch(monkeypatch) -> None:
    calls: list[str] = []

    def fake_fetch(registry: str, repo: str, ref: str, token: str, timeout: float):
        calls.append(ref)
        arch = {"sha256:amd64entry": "amd64", "sha256:arm64entry": "arm64"}[ref]
        return single_arch_manifest(arch), MANIFEST_MEDIA

    monkeypatch.setattr(script, "local_arch", lambda: "amd64")
    monkeypatch.setattr(script, "fetch_manifest", fake_fetch)
    manifest = script.resolve_platform(
        dual_arch_index(), INDEX_MEDIA, "ghcr.io", "org/img", "tok", 30.0
    )
    assert calls == ["sha256:amd64entry"]
    assert manifest["layers"][0]["digest"] == "sha256:layer-amd64"


def test_resolve_platform_missing_arch_raises() -> None:
    with pytest.raises(ValueError, match="no linux/riscv64"):
        script.resolve_platform(
            dual_arch_index(), INDEX_MEDIA, "ghcr.io", "org/img", "tok", 30.0, "riscv64"
        )


def test_resolve_platform_non_index_passes_through() -> None:
    single = single_arch_manifest("arm64")
    assert (
        script.resolve_platform(single, MANIFEST_MEDIA, "ghcr.io", "org/img", "tok", 30.0, "amd64")
        is single
    )


# ---------------------------------------------------------------------------
# fetch_token — timeout pass-through
# ---------------------------------------------------------------------------


def test_fetch_token_passes_timeout(monkeypatch) -> None:
    captured: dict = {}

    class FakeReply:
        def read(self, *args):
            return json.dumps({"token": "tok-123"}).encode()

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    def fake_urlopen(request, timeout):
        captured["timeout"] = timeout
        captured["url"] = request.full_url
        return FakeReply()

    monkeypatch.setattr(script.urllib.request, "urlopen", fake_urlopen)
    token = script.fetch_token("ghcr.io", "org/img", 12.5)
    assert token == "tok-123"
    assert captured["timeout"] == 12.5
    assert captured["url"] == "https://ghcr.io/token?scope=repository:org/img:pull"


# ---------------------------------------------------------------------------
# probe_throughput — timing semantics
# ---------------------------------------------------------------------------


def test_probe_throughput_times_every_counted_byte(monkeypatch) -> None:
    # The clock starts before the first read: with a fake clock that burns
    # one second per read, two 64 KiB chunks must account for 2.0s. The old
    # start-after-first-read code reported 1.0s for the same trace.
    now = {"t": 1000.0}
    monkeypatch.setattr(script.time, "monotonic", lambda: now["t"])

    class FakeReply:
        def __init__(self, chunks):
            self.chunks = list(chunks)

        def read(self, size):
            now["t"] += 1.0
            return self.chunks.pop(0) if self.chunks else b""

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    monkeypatch.setattr(
        script,
        "_open",
        lambda url, headers=None, timeout=30.0: FakeReply([b"a" * 65536, b"b" * 65536]),
    )
    read, elapsed = script.probe_throughput("ghcr.io", "org/img", "tok", "sha256:x", 131072, 30.0)
    assert read == 131072
    assert elapsed == 2.0


def test_probe_throughput_empty_reply_reads_zero(monkeypatch) -> None:
    class FakeReply:
        def read(self, size):
            return b""

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    monkeypatch.setattr(script, "_open", lambda url, headers=None, timeout=30.0: FakeReply())
    read, _elapsed = script.probe_throughput("ghcr.io", "org/img", "tok", "sha256:x", 4096, 30.0)
    assert read == 0


# ---------------------------------------------------------------------------
# main — verdict paths, argument validation, end-to-end platform selection
# ---------------------------------------------------------------------------


def _wire_main(monkeypatch, *, layer_total: int, probe_result, manifest=None):
    monkeypatch.setattr(script, "fetch_token", lambda registry, repo, timeout: "tok")
    served = manifest or {
        "mediaType": MANIFEST_MEDIA,
        "layers": [{"digest": "sha256:big", "size": layer_total}],
    }
    monkeypatch.setattr(script, "fetch_manifest", lambda *a, **k: (served, MANIFEST_MEDIA))
    monkeypatch.setattr(script, "probe_throughput", lambda *a, **k: probe_result)


def test_main_fast_path_returns_zero(monkeypatch) -> None:
    _wire_main(
        monkeypatch,
        layer_total=20 * 1024 * 1024,
        probe_result=(4 * 1024 * 1024, 2.0),  # 2 MiB/s -> 10 s estimate
    )
    assert script.main(["--image", "ghcr.io/org/img:v1"]) == 0


def test_main_slow_path_returns_one(monkeypatch) -> None:
    _wire_main(
        monkeypatch,
        layer_total=200 * 1024 * 1024 * 1024,
        probe_result=(4 * 1024 * 1024, 2.0),  # 2 MiB/s -> ~27 h estimate
    )
    assert script.main(["--image", "ghcr.io/org/img:v1"]) == 1


def test_main_no_download_returns_two(monkeypatch) -> None:
    _wire_main(monkeypatch, layer_total=1024, probe_result=(0, 0.0))
    assert script.main(["--image", "ghcr.io/org/img:v1"]) == 2


def test_main_http_error_returns_two(monkeypatch) -> None:
    monkeypatch.setattr(script, "fetch_token", lambda registry, repo, timeout: "tok")

    def boom(*args, **kwargs):
        raise urllib.error.HTTPError("https://ghcr.io/v2/x", 403, "Forbidden", {}, None)

    monkeypatch.setattr(script, "fetch_manifest", boom)
    assert script.main(["--image", "ghcr.io/org/img:v1"]) == 2


@pytest.mark.parametrize(
    "flag",
    ["--probe-mb", "--max-estimate-minutes", "--timeout"],
)
@pytest.mark.parametrize("value", ["0", "-1", "nan", "inf"])
def test_main_rejects_non_positive_or_non_finite_flags(monkeypatch, flag: str, value: str) -> None:
    # Issue #631 review, blocker 2: <= 0 / nan / inf must fail fast with a
    # clear message (exit 2), never steer the verdict.
    assert script.main(["--image", "ghcr.io/org/img:v1", flag, value]) == 2


def test_main_platform_flag_selects_arch_end_to_end(monkeypatch) -> None:
    # End-to-end pin for the review's core complaint: on a dual-arch index,
    # `--platform linux/arm64` must fetch the arm64 manifest digest.
    monkeypatch.setattr(script, "fetch_token", lambda registry, repo, timeout: "tok")
    refs: list[str] = []

    def fake_fetch_manifest(registry: str, repo: str, ref: str, token: str, timeout: float):
        refs.append(ref)
        if ref == "v1":
            return dual_arch_index(), INDEX_MEDIA
        arch = {"sha256:amd64entry": "amd64", "sha256:arm64entry": "arm64"}[ref]
        return single_arch_manifest(arch), MANIFEST_MEDIA

    monkeypatch.setattr(script, "fetch_manifest", fake_fetch_manifest)
    monkeypatch.setattr(script, "probe_throughput", lambda *a, **k: (4 * 1024 * 1024, 2.0))
    code = script.main(
        ["--image", "ghcr.io/org/img:v1", "--platform", "linux/arm64", "--probe-mb", "1"]
    )
    assert code == 0
    assert refs == ["v1", "sha256:arm64entry"]


def test_main_prints_no_fake_latest_for_digest_ref(monkeypatch, capsys) -> None:
    _wire_main(
        monkeypatch,
        layer_total=1024 * 1024,
        probe_result=(1024 * 1024, 1.0),
    )
    code = script.main(["--image", "ghcr.io/org/img@sha256:abc", "--probe-mb", "1"])
    out = capsys.readouterr().out
    assert code == 0
    assert "img@sha256:abc" in out
    assert ":latest@sha256" not in out


def test_main_prints_platform_in_linux_arch_order(monkeypatch, capsys) -> None:
    _wire_main(
        monkeypatch,
        layer_total=1024 * 1024,
        probe_result=(1024 * 1024, 1.0),
    )
    script.main(["--image", "ghcr.io/org/img:v1", "--platform", "arm64"])
    out = capsys.readouterr().out
    assert "platform : linux/arm64" in out


def test_default_image_tag_matches_deploy_compose() -> None:
    # zhu-chen (#631): the script default must be the tag deployment
    # actually pulls, or the probe measures a different image than the one
    # users end up with.
    image_line = next(
        line.strip()
        for line in COMPOSE_PATH.read_text(encoding="utf-8").splitlines()
        if line.strip().startswith("image:")
    )
    deployed = image_line.split("image:", 1)[1].strip()
    assert script.DEFAULT_IMAGE == deployed
