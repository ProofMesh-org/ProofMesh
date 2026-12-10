import json
from pathlib import Path
import subprocess
import sys
import zipfile

ROOT = Path(__file__).resolve().parents[1]
FORBIDDEN = {"db", "service", "server", "rpc", "verifier_pool", "queue_backend",
             "submissions", "exploration", "merger", "certificates"}


def test_build_worker_zipapp_is_host_free(tmp_path):
    result = subprocess.run([sys.executable, str(ROOT / "scripts" / "build_worker.py"),
                             "--out", str(tmp_path)],
                            cwd=ROOT, capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stdout + result.stderr
    manifest = json.loads((tmp_path / "worker-bundle.json").read_text(encoding="utf-8"))
    assert manifest["schema"] == 1
    assert manifest["worker_version"]
    from proofmesh.worker_version import WORKER_PROTOCOL
    assert manifest["protocol"] == {"min": WORKER_PROTOCOL, "max": WORKER_PROTOCOL}
    assert manifest["files"]["worker.pyz"]["sha256"]
    assert not (set(manifest["modules"]) & FORBIDDEN)
    with zipfile.ZipFile(tmp_path / "worker.pyz") as archive:
        names = archive.namelist()
    assert "__main__.py" in names
    assert "proofmesh/worker.py" in names
    assert "proofmesh/redirect.py" in names
    assert "proofmesh/worker_version.py" in names
    assert not any(name.startswith("proofmesh/db") or name.startswith("proofmesh/server") for name in names)

    version = subprocess.run([sys.executable, "-I", str(tmp_path / "worker.pyz"), "--version"],
                             capture_output=True, text=True, timeout=30)
    assert version.returncode == 0, version.stderr
    assert version.stdout.strip() == manifest["worker_version"]


def test_worker_help_advertises_token_file(tmp_path):
    subprocess.run([sys.executable, str(ROOT / "scripts" / "build_worker.py"),
                    "--out", str(tmp_path)], cwd=ROOT, check=True,
                   capture_output=True, timeout=120)
    result = subprocess.run([sys.executable, "-I", str(tmp_path / "worker.pyz"), "--help"],
                            capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr
    assert "--token-file" in result.stdout


def _build(tmp_path, runtime):
    runtime_path = tmp_path / "runtime.json"
    runtime_path.write_text(json.dumps(runtime), encoding="utf-8")
    result = subprocess.run([sys.executable, str(ROOT / "scripts" / "build_worker.py"),
                             "--out", str(tmp_path / "dist"), "--runtime-json", str(runtime_path)],
                            cwd=ROOT, capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stdout + result.stderr
    return json.loads((tmp_path / "dist" / "worker-bundle.json").read_text(encoding="utf-8"))


def test_runtime_images_stay_metadata_and_never_become_argv(tmp_path):
    image = "ghcr.io/proofmesh/verifier@sha256:" + "a" * 64
    runtime = {
        "backend": "docker",
        "lean_toolchain": "leanprover/lean4:v4.36.0",
        "tier": "heavy",
        "images": {"l1": image, "l2": "ghcr.io/proofmesh/verifier-l2@sha256:" + "b" * 64},
    }
    manifest = _build(tmp_path, runtime)
    # runtime.images is retained for the Host to record the baseline, not to build argv.
    assert manifest["runtime"] == runtime
    assert image not in json.dumps(manifest["argv"])
    assert not {"--l1-image", "--l2-image", "--remote-l2", "--unsafe-host-l1", "--l1-sandbox"} & set(manifest["argv"])
    assert "--admission" not in manifest["argv"]
    assert "--backend" not in manifest["argv"] and "--dev-mock" not in manifest["argv"]
    assert manifest["argv"][manifest["argv"].index("--tier") + 1] == "heavy"


def test_runtime_json_without_tier_keeps_basic_default(tmp_path):
    manifest = _build(tmp_path, {"backend": "lean", "lean_toolchain": "leanprover/lean4:v4.36.0"})
    assert "--tier" not in manifest["argv"]
    assert "--backend" not in manifest["argv"] and "--dev-mock" not in manifest["argv"]


def test_runtime_json_mock_backend_uses_dev_mock_flag(tmp_path):
    manifest = _build(tmp_path, {"backend": "mock", "lean_toolchain": "leanprover/lean4:v4.36.0"})
    assert manifest["argv"][-1] == "--dev-mock"
    assert "--backend" not in manifest["argv"]


def test_runtime_json_rejects_an_unknown_tier(tmp_path):
    runtime_path = tmp_path / "runtime.json"
    runtime_path.write_text(json.dumps({"tier": "gpu"}), encoding="utf-8")
    result = subprocess.run([sys.executable, str(ROOT / "scripts" / "build_worker.py"),
                             "--out", str(tmp_path / "dist"), "--runtime-json", str(runtime_path)],
                            cwd=ROOT, capture_output=True, text=True, timeout=120)
    assert result.returncode == 2
    assert "runtime tier must be basic or heavy" in result.stderr


def test_argv_json_overrides_default(tmp_path):
    argv = ["{python}", "-I", "{artifact}", "--url", "{host}", "--token-file", "{token_file}",
            "--dev-mock", "--admission"]
    argv_path = tmp_path / "argv.json"
    argv_path.write_text(json.dumps(argv), encoding="utf-8")
    result = subprocess.run([sys.executable, str(ROOT / "scripts" / "build_worker.py"),
                             "--out", str(tmp_path / "dist"), "--argv-json", str(argv_path)],
                            cwd=ROOT, capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stdout + result.stderr
    manifest = json.loads((tmp_path / "dist" / "worker-bundle.json").read_text(encoding="utf-8"))
    assert manifest["argv"] == argv
