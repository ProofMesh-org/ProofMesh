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
